-- StraviaWorker CE 基础持久化层：
-- 1. 新增 9 张 CE 核心表（workers、凭据、注册令牌、模型快照、传输授权、引擎规格缓存、许可同意、下载任务与音频转写派生物）；
-- 2. 原地演进 models（扩展 purpose 至 5 态）、model_backends（Provider/WorkerEngine 多态目标 + ON DELETE RESTRICT）、
--    target_attempt_observations（一次性受控重建换双端严格 NULL + 互斥 CHECK + 物理计量列 + worker 局部索引）；
-- 3. O(1) 扩展 stats_usage_buckets / stats_usage_checkpoints（不回填历史桶），重建 stats_usage_* 视图与结转触发器，
--    新增 scope = 'worker'、隔离 scope = 'provider'，并收紧 avg_output_tps 分母防止非文本尝试污染。

-- ---------------------------------------------------------------------------
-- 1. 9 张 CE 新增表
-- ---------------------------------------------------------------------------

CREATE TABLE workers (
    id                TEXT PRIMARY KEY CHECK (length(trim(id)) > 0),
    deployment_mode   TEXT NOT NULL CHECK (deployment_mode IN ('managed_sidecar', 'remote')),
    name              TEXT NOT NULL CHECK (length(trim(name)) > 0),
    notes             TEXT NOT NULL DEFAULT '',
    tags              TEXT NOT NULL DEFAULT '[]'
        CHECK (typeof(tags) = 'text' AND CASE WHEN json_valid(tags) THEN json_type(tags) = 'array' ELSE 0 END),
    admin_state       TEXT NOT NULL CHECK (admin_state IN ('pending', 'active', 'draining', 'disabled', 'revoked')),
    node_policy       TEXT NOT NULL DEFAULT '{}'
        CHECK (typeof(node_policy) = 'text' AND CASE WHEN json_valid(node_policy) THEN json_type(node_policy) = 'object' ELSE 0 END),
    cost_config_json  TEXT
        CHECK (cost_config_json IS NULL OR (typeof(cost_config_json) = 'text' AND CASE WHEN json_valid(cost_config_json) THEN json_type(cost_config_json) = 'object' ELSE 0 END)),
    hardware_snapshot TEXT
        CHECK (hardware_snapshot IS NULL OR (typeof(hardware_snapshot) = 'text' AND CASE WHEN json_valid(hardware_snapshot) THEN json_type(hardware_snapshot) = 'object' ELSE 0 END)),
    runtime_snapshot  TEXT
        CHECK (runtime_snapshot IS NULL OR (typeof(runtime_snapshot) = 'text' AND CASE WHEN json_valid(runtime_snapshot) THEN json_type(runtime_snapshot) = 'object' ELSE 0 END)),
    last_seen_at      INTEGER,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_workers_singleton_sidecar
    ON workers (deployment_mode)
    WHERE deployment_mode = 'managed_sidecar';

CREATE INDEX idx_workers_admin_state
    ON workers (admin_state);

CREATE TABLE worker_credentials (
    key_id       TEXT PRIMARY KEY CHECK (length(trim(key_id)) > 0),
    worker_id    TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    secret_hash  TEXT NOT NULL CHECK (length(trim(secret_hash)) > 0),
    status       TEXT NOT NULL CHECK (status IN ('active', 'retiring', 'revoked')),
    expires_at   INTEGER,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    CHECK (status <> 'retiring' OR expires_at IS NOT NULL)
);

CREATE UNIQUE INDEX idx_worker_credentials_active_worker
    ON worker_credentials (worker_id)
    WHERE status = 'active';

CREATE INDEX idx_worker_credentials_worker_status
    ON worker_credentials (worker_id, status);

CREATE INDEX idx_worker_credentials_retiring_expires
    ON worker_credentials (expires_at)
    WHERE status = 'retiring';

CREATE TABLE worker_enrollment_tokens (
    token_hash  TEXT PRIMARY KEY CHECK (length(trim(token_hash)) > 0),
    worker_id   TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    expires_at  INTEGER NOT NULL,
    consumed_at INTEGER,
    revoked_at  INTEGER,
    created_at  INTEGER NOT NULL,
    CHECK (consumed_at IS NULL OR revoked_at IS NULL)
);

CREATE INDEX idx_worker_enrollment_tokens_worker
    ON worker_enrollment_tokens (worker_id);

CREATE INDEX idx_worker_enrollment_tokens_expires
    ON worker_enrollment_tokens (expires_at);

CREATE TABLE worker_models (
    worker_id         TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    engine_id         TEXT NOT NULL CHECK (length(trim(engine_id)) > 0),
    model_id          TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
    install_state     TEXT NOT NULL CHECK (install_state IN ('ready', 'unavailable')),
    capabilities_json TEXT NOT NULL
        CHECK (typeof(capabilities_json) = 'text' AND CASE WHEN json_valid(capabilities_json) THEN json_type(capabilities_json) = 'object' ELSE 0 END),
    source_meta_json  TEXT NOT NULL
        CHECK (typeof(source_meta_json) = 'text' AND CASE WHEN json_valid(source_meta_json) THEN json_type(source_meta_json) = 'object' ELSE 0 END),
    disk_bytes        INTEGER NOT NULL DEFAULT 0 CHECK (disk_bytes >= 0),
    last_reported_at  INTEGER NOT NULL,
    selection_policy  TEXT NOT NULL DEFAULT 'auto' CHECK (selection_policy IN ('auto', 'force_disabled')),
    display_name      TEXT CHECK (display_name IS NULL OR length(trim(display_name)) > 0),
    defaults_json     TEXT NOT NULL DEFAULT '{}'
        CHECK (typeof(defaults_json) = 'text' AND CASE WHEN json_valid(defaults_json) THEN json_type(defaults_json) = 'object' ELSE 0 END),
    cost_config_json  TEXT
        CHECK (cost_config_json IS NULL OR (typeof(cost_config_json) = 'text' AND CASE WHEN json_valid(cost_config_json) THEN json_type(cost_config_json) = 'object' ELSE 0 END)),
    updated_at        INTEGER NOT NULL,
    PRIMARY KEY (worker_id, engine_id, model_id)
);

CREATE INDEX idx_worker_models_engine_state
    ON worker_models (engine_id, install_state);

CREATE TABLE worker_transfer_grants (
    token_hash                 TEXT PRIMARY KEY CHECK (length(trim(token_hash)) > 0),
    direction                  TEXT NOT NULL CHECK (direction IN ('download', 'upload')),
    worker_id                  TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    task_id                    TEXT NOT NULL CHECK (length(trim(task_id)) > 0),
    principal                  TEXT CHECK (principal IS NULL OR length(trim(principal)) > 0),
    source_kind                TEXT CHECK (source_kind IS NULL OR source_kind IN ('artifact', 'ephemeral_file')),
    artifact_id                TEXT REFERENCES artifacts(id) ON DELETE CASCADE,
    ephemeral_key              TEXT CHECK (ephemeral_key IS NULL OR length(trim(ephemeral_key)) > 0),
    max_bytes                  INTEGER CHECK (max_bytes IS NULL OR max_bytes > 0),
    allowed_mime_prefixes_json TEXT
        CHECK (allowed_mime_prefixes_json IS NULL OR (typeof(allowed_mime_prefixes_json) = 'text' AND CASE WHEN json_valid(allowed_mime_prefixes_json) THEN json_type(allowed_mime_prefixes_json) = 'array' ELSE 0 END)),
    status                     TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'consumed', 'revoked')),
    upload_receipt             TEXT UNIQUE CHECK (upload_receipt IS NULL OR length(trim(upload_receipt)) > 0),
    result_artifact_id         TEXT REFERENCES artifacts(id) ON DELETE SET NULL,
    expires_at                 INTEGER NOT NULL,
    created_at                 INTEGER NOT NULL,
    consumed_at                INTEGER,
    CHECK (
        (
            direction = 'download'
            AND source_kind IS NOT NULL
            AND (
                (source_kind = 'artifact' AND artifact_id IS NOT NULL AND ephemeral_key IS NULL)
                OR (source_kind = 'ephemeral_file' AND artifact_id IS NULL AND ephemeral_key IS NOT NULL)
            )
            AND max_bytes IS NULL
            AND allowed_mime_prefixes_json IS NULL
            AND upload_receipt IS NULL
            AND result_artifact_id IS NULL
        )
        OR (
            direction = 'upload'
            AND source_kind IS NULL
            AND artifact_id IS NULL
            AND ephemeral_key IS NULL
            AND principal IS NOT NULL
            AND max_bytes IS NOT NULL
            AND allowed_mime_prefixes_json IS NOT NULL
        )
    )
);

CREATE INDEX idx_worker_transfer_grants_expires
    ON worker_transfer_grants (expires_at);

CREATE INDEX idx_worker_transfer_grants_task
    ON worker_transfer_grants (worker_id, task_id);

CREATE INDEX idx_worker_transfer_grants_ephemeral
    ON worker_transfer_grants (ephemeral_key)
    WHERE ephemeral_key IS NOT NULL;

CREATE TABLE worker_engine_spec_caches (
    engine_id     TEXT NOT NULL CHECK (length(trim(engine_id)) > 0),
    engine_tag    TEXT NOT NULL CHECK (length(trim(engine_tag)) > 0),
    specs_json    TEXT NOT NULL
        CHECK (typeof(specs_json) = 'text' AND CASE WHEN json_valid(specs_json) THEN json_type(specs_json) IN ('object', 'array') ELSE 0 END),
    licenses_json TEXT NOT NULL
        CHECK (typeof(licenses_json) = 'text' AND CASE WHEN json_valid(licenses_json) THEN json_type(licenses_json) IN ('object', 'array') ELSE 0 END),
    etag          TEXT CHECK (etag IS NULL OR length(trim(etag)) > 0),
    source_kind   TEXT NOT NULL CHECK (source_kind IN ('github_upstream', 'stravia_updater', 'local_import')),
    fetched_at    INTEGER NOT NULL,
    PRIMARY KEY (engine_id, engine_tag)
);

CREATE TABLE worker_model_license_acceptances (
    model_source_key TEXT NOT NULL CHECK (length(trim(model_source_key)) > 0),
    license_id       TEXT NOT NULL CHECK (length(trim(license_id)) > 0),
    accepted_by      TEXT NOT NULL CHECK (length(trim(accepted_by)) > 0),
    accepted_at      INTEGER NOT NULL,
    PRIMARY KEY (model_source_key, license_id)
);

CREATE TABLE worker_model_download_jobs (
    id                TEXT PRIMARY KEY CHECK (length(trim(id)) > 0),
    worker_id         TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    engine_id         TEXT NOT NULL CHECK (length(trim(engine_id)) > 0),
    worker_model_id   TEXT NOT NULL CHECK (length(trim(worker_model_id)) > 0),
    status            TEXT NOT NULL CHECK (status IN ('queued', 'running', 'paused', 'completed', 'failed', 'cancelled')),
    stage             TEXT CHECK (stage IS NULL OR stage IN ('preflight', 'probing_mirrors', 'downloading', 'verifying', 'committing')),
    request_spec_json TEXT NOT NULL
        CHECK (typeof(request_spec_json) = 'text' AND CASE WHEN json_valid(request_spec_json) THEN json_type(request_spec_json) = 'object' ELSE 0 END),
    total_bytes       INTEGER NOT NULL DEFAULT 0 CHECK (total_bytes >= 0),
    downloaded_bytes  INTEGER NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0),
    selected_mirror   TEXT CHECK (selected_mirror IS NULL OR length(trim(selected_mirror)) > 0),
    retry_count       INTEGER NOT NULL DEFAULT 0 CHECK (retry_count >= 0),
    error_code        TEXT CHECK (error_code IS NULL OR length(trim(error_code)) > 0),
    error_message     TEXT,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    finished_at       INTEGER
);

CREATE UNIQUE INDEX idx_worker_download_jobs_active_model
    ON worker_model_download_jobs (worker_id, engine_id, worker_model_id)
    WHERE status IN ('queued', 'running', 'paused');

CREATE INDEX idx_worker_download_jobs_worker_queue
    ON worker_model_download_jobs (worker_id, status, created_at);

CREATE INDEX idx_worker_download_jobs_finished
    ON worker_model_download_jobs (finished_at)
    WHERE finished_at IS NOT NULL;

CREATE TABLE audio_transcript_derivatives (
    source_artifact_id     TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    stt_route_id           TEXT NOT NULL CHECK (length(trim(stt_route_id)) > 0),
    params_hash            TEXT NOT NULL CHECK (length(trim(params_hash)) > 0),
    principal              TEXT NOT NULL CHECK (length(trim(principal)) > 0),
    derivative_artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    audio_duration_ms      INTEGER CHECK (audio_duration_ms IS NULL OR audio_duration_ms >= 0),
    created_at             INTEGER NOT NULL,
    PRIMARY KEY (source_artifact_id, stt_route_id, params_hash)
);

CREATE INDEX idx_audio_transcript_derivatives_derivative
    ON audio_transcript_derivatives (derivative_artifact_id);

-- ---------------------------------------------------------------------------
-- 2. 先卸载依赖重建表与统计桶/检查点的视图和触发器
-- ---------------------------------------------------------------------------

DROP VIEW IF EXISTS stats_usage_turn_source;
DROP VIEW IF EXISTS stats_usage_attempt_source;
DROP VIEW IF EXISTS stats_usage_run_source;
DROP VIEW IF EXISTS stats_usage_run_recovery_source;
DROP VIEW IF EXISTS stats_usage_rejection_source;
DROP VIEW IF EXISTS stats_model_breakdown_attempt_source;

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
DROP TRIGGER IF EXISTS stats_model_breakdown_debit;
DROP TRIGGER IF EXISTS stats_model_breakdown_attempt_insert;
DROP TRIGGER IF EXISTS stats_model_breakdown_attempt_update;
DROP TRIGGER IF EXISTS stats_model_breakdown_attempt_reclaim;
DROP TRIGGER IF EXISTS api_key_spend_credit_insert;
DROP TRIGGER IF EXISTS api_key_spend_credit_update;
DROP TRIGGER IF EXISTS target_attempt_observations_boolean_insert;
DROP TRIGGER IF EXISTS target_attempt_observations_boolean_update;
DROP TRIGGER IF EXISTS model_backends_contract_insert;
DROP TRIGGER IF EXISTS model_backends_contract_update;
DROP TRIGGER IF EXISTS models_contract_insert;
DROP TRIGGER IF EXISTS models_contract_update;

-- ---------------------------------------------------------------------------
-- 3. 原地演进 models（扩展 purpose CHECK 到 5 态）
-- ---------------------------------------------------------------------------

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
        CHECK (purpose IS NULL OR purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription'))
);

INSERT INTO models_new (
    id, model_id, balance, is_enabled, priority, created_at, display_name,
    default_thinking_level, billing_json, purpose
)
SELECT id, model_id, balance, is_enabled, priority, created_at, display_name,
       default_thinking_level, billing_json, purpose
FROM models;

DROP TABLE models;
ALTER TABLE models_new RENAME TO models;
CREATE UNIQUE INDEX idx_models_route_id ON models(model_id);

-- ---------------------------------------------------------------------------
-- 4. 原地演进 model_backends（多态 TargetDestination + ON DELETE RESTRICT）
-- ---------------------------------------------------------------------------

CREATE TABLE model_backends_new (
    id                     TEXT PRIMARY KEY,
    model_id               TEXT NOT NULL REFERENCES models(id) ON DELETE CASCADE,
    backend_kind           TEXT NOT NULL DEFAULT 'provider' CHECK (backend_kind IN ('provider', 'worker')),
    provider_id            TEXT REFERENCES providers(id) ON DELETE RESTRICT,
    worker_id              TEXT REFERENCES workers(id) ON DELETE RESTRICT,
    worker_engine_id       TEXT,
    model                  TEXT NOT NULL CHECK (length(trim(model)) > 0),
    priority               INTEGER NOT NULL DEFAULT 0,
    created_at             TEXT NOT NULL DEFAULT (datetime('now')),
    thinking_level_map     TEXT NOT NULL DEFAULT '[{"level":"off","control":{"type":"hidden"},"source":"generated"},{"level":"minimal","control":{"type":"hidden"},"source":"generated"},{"level":"low","control":{"type":"hidden"},"source":"generated"},{"level":"medium","control":{"type":"hidden"},"source":"generated"},{"level":"high","control":{"type":"hidden"},"source":"generated"},{"level":"xhigh","control":{"type":"hidden"},"source":"generated"},{"level":"max","control":{"type":"hidden"},"source":"generated"}]'
        CHECK (json_valid(thinking_level_map)),
    first_token_timeout_ms INTEGER NOT NULL DEFAULT 120000,
    target_retry_budget    INTEGER NOT NULL DEFAULT 5,
    target_cooldown_ms     INTEGER NOT NULL DEFAULT 120000,
    enabled                INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    config_mode            TEXT NOT NULL DEFAULT 'shared' CHECK (config_mode IN ('shared', 'custom')),
    max_queue_wait_ms      INTEGER CHECK (max_queue_wait_ms IS NULL OR max_queue_wait_ms >= 0),
    CHECK (
        (
            backend_kind = 'provider'
            AND provider_id IS NOT NULL
            AND worker_id IS NULL
            AND worker_engine_id IS NULL
        )
        OR (
            backend_kind = 'worker'
            AND provider_id IS NULL
            AND worker_id IS NOT NULL
            AND length(trim(worker_id)) > 0
            AND worker_engine_id IS NOT NULL
            AND length(trim(worker_engine_id)) > 0
        )
    )
);

INSERT INTO model_backends_new (
    id, model_id, backend_kind, provider_id, worker_id, worker_engine_id, model,
    priority, created_at, thinking_level_map, first_token_timeout_ms,
    target_retry_budget, target_cooldown_ms, enabled, config_mode, max_queue_wait_ms
)
SELECT id, model_id, 'provider', provider_id, NULL, NULL, model,
       priority, created_at, thinking_level_map, first_token_timeout_ms,
       target_retry_budget, target_cooldown_ms, enabled, config_mode, NULL
FROM model_backends;

DROP TABLE model_backends;
ALTER TABLE model_backends_new RENAME TO model_backends;
CREATE INDEX idx_model_backends_model_id ON model_backends(model_id);
CREATE INDEX idx_model_backends_worker
    ON model_backends (worker_id, worker_engine_id, model)
    WHERE worker_id IS NOT NULL;

-- ---------------------------------------------------------------------------
-- 5. 一次性受控 12 步重建 target_attempt_observations
-- ---------------------------------------------------------------------------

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
    id, model_turn_id, run_id, interaction_id, target_id,
    backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id,
    upstream_model, protocol, status, status_code, error_code,
    started_at, finished_at, duration_ms, first_token_ms,
    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
    image_count, input_characters, audio_duration_ms,
    usage_recorded, last_event_sequence,
    error_source, error_message, upstream_error_code,
    cost_basis, cost_usd_nanos, cost_custom_nanos,
    billing_state, billing_usd_nanos, billing_custom_nanos
)
SELECT
    id, model_turn_id, run_id, interaction_id, target_id,
    'provider', provider_id, provider_name, NULL, NULL, NULL,
    upstream_model, protocol, status, status_code, error_code,
    started_at, finished_at, duration_ms, first_token_ms,
    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
    NULL, NULL, NULL,
    usage_recorded, last_event_sequence,
    error_source, error_message, upstream_error_code,
    cost_basis, cost_usd_nanos, cost_custom_nanos,
    billing_state, billing_usd_nanos, billing_custom_nanos
FROM target_attempt_observations;

DROP TABLE target_attempt_observations;
ALTER TABLE target_attempt_observations_new RENAME TO target_attempt_observations;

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

-- ---------------------------------------------------------------------------
-- 6. stats_usage_buckets / stats_usage_checkpoints O(1) 增量加列（不回填历史桶）
-- ---------------------------------------------------------------------------

ALTER TABLE stats_usage_buckets ADD COLUMN image_count_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_usage_buckets ADD COLUMN input_characters_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_usage_buckets ADD COLUMN audio_duration_ms_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_usage_buckets ADD COLUMN audio_duration_known_count INTEGER NOT NULL DEFAULT 0;

ALTER TABLE stats_usage_checkpoints ADD COLUMN image_count_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_usage_checkpoints ADD COLUMN input_characters_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_usage_checkpoints ADD COLUMN audio_duration_ms_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_usage_checkpoints ADD COLUMN audio_duration_known_count INTEGER NOT NULL DEFAULT 0;

-- ---------------------------------------------------------------------------
-- 7. 重建 stats_usage_* 视图（含 scope = 'worker' 与 avg_output_tps 分母收紧）
-- ---------------------------------------------------------------------------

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
    COALESCE(t.finished_at-t.started_at,0) AS duration_ms_sum,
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
    0 AS audio_duration_known_count
FROM model_turn_observations t
UNION ALL
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'model' AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id,'') AS entity_id,
    COALESCE(NULLIF(t.model_display_name,''),t.route_id) AS label,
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
    COALESCE(t.finished_at-t.started_at,0) AS duration_ms_sum,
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
    0 AS audio_duration_known_count
FROM model_turn_observations t
UNION ALL
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'api_key' AS scope,
    COALESCE(t.api_key_id,'') AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name,''),t.api_key_id,'Unknown API Key') AS label,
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
    COALESCE(t.finished_at-t.started_at,0) AS duration_ms_sum,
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
    0 AS audio_duration_known_count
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
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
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
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count,0) ELSE 0 END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters,0) ELSE 0 END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms,0) ELSE 0 END AS audio_duration_ms_sum,
    CASE WHEN a.status='completed' AND a.audio_duration_ms IS NOT NULL THEN 1 ELSE 0 END AS audio_duration_known_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'model' AS scope,
    t.route_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(t.route_id,'') AS entity_id,
    COALESCE(NULLIF(t.model_display_name,''),t.route_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    0 AS upstream_request_count,
    0 AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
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
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count,0) ELSE 0 END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters,0) ELSE 0 END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms,0) ELSE 0 END AS audio_duration_ms_sum,
    CASE WHEN a.status='completed' AND a.audio_duration_ms IS NOT NULL THEN 1 ELSE 0 END AS audio_duration_known_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'api_key' AS scope,
    COALESCE(t.api_key_id,'') AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    t.api_key_id AS entity_id,
    COALESCE(NULLIF(t.api_key_name,''),t.api_key_id,'Unknown API Key') AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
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
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count,0) ELSE 0 END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters,0) ELSE 0 END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms,0) ELSE 0 END AS audio_duration_ms_sum,
    CASE WHEN a.status='completed' AND a.audio_duration_ms IS NOT NULL THEN 1 ELSE 0 END AS audio_duration_known_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'provider' AS scope,
    a.provider_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.provider_id,'') AS entity_id,
    COALESCE(NULLIF(a.provider_name,''),a.provider_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms,0) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count,0) ELSE 0 END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters,0) ELSE 0 END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms,0) ELSE 0 END AS audio_duration_ms_sum,
    CASE WHEN a.status='completed' AND a.audio_duration_ms IS NOT NULL THEN 1 ELSE 0 END AS audio_duration_known_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
WHERE a.backend_kind = 'provider'
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'worker' AS scope,
    a.worker_id AS identity,
    (t.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(a.worker_id,'') AS entity_id,
    COALESCE(NULLIF(a.worker_name,''),a.worker_id) AS label,
    0 AS request_count,
    0 AS terminal_request_count,
    0 AS failed_request_count,
    0 AS recovered_request_count,
    0 AS recovery_known_request_count,
    CASE WHEN a.status='completed' OR (a.status='failed' AND a.error_source='upstream') THEN 1 ELSE 0 END AS upstream_request_count,
    CASE WHEN a.status='failed' AND a.error_source='upstream' THEN 1 ELSE 0 END AS upstream_error_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN a.reasoning_tokens ELSE 0 END AS reasoning_tokens_sum,
    CASE WHEN a.status='completed' AND a.reasoning_tokens IS NOT NULL THEN 1 ELSE 0 END AS reasoning_tokens_known,
    COALESCE(a.duration_ms,0) AS duration_ms_sum,
    CASE WHEN a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS duration_ms_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.first_token_ms,0) ELSE 0 END AS first_token_ms_sum,
    CASE WHEN a.status='completed' AND a.first_token_ms IS NOT NULL THEN 1 ELSE 0 END AS first_token_ms_count,
    CASE WHEN a.status='completed' THEN 1 ELSE 0 END AS successful_attempt_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS successful_output_known_count,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN 1 ELSE 0 END AS successful_duration_known_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.output_tokens,0) ELSE 0 END AS successful_output_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL AND a.duration_ms IS NOT NULL THEN a.duration_ms ELSE 0 END AS successful_duration_sum,
    t.started_at AS last_used_at,
    CASE WHEN a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS cost_custom_nanos,
    CASE WHEN a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS cost_usd_unconverted_nanos,
    CASE WHEN a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis IS NOT NULL AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS cost_unknown_count,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NOT NULL THEN a.cost_custom_nanos ELSE 0 END AS payg_cost_custom_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_custom_nanos IS NULL THEN COALESCE(a.cost_usd_nanos,0) ELSE 0 END AS payg_cost_usd_unconverted_nanos,
    CASE WHEN a.cost_basis='usage' AND a.cost_usd_nanos IS NOT NULL THEN 1 ELSE 0 END AS payg_cost_known_count,
    CASE WHEN a.status <> 'running' AND a.cost_basis='usage' AND a.cost_usd_nanos IS NULL THEN 1 ELSE 0 END AS payg_cost_unknown_count,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NOT NULL THEN a.billing_custom_nanos ELSE 0 END AS billing_custom_nanos,
    CASE WHEN a.billing_state='charged' AND a.billing_custom_nanos IS NULL THEN COALESCE(a.billing_usd_nanos,0) ELSE 0 END AS billing_usd_unconverted_nanos,
    CASE WHEN a.billing_state='charged' THEN 1 ELSE 0 END AS billing_charged_count,
    CASE WHEN a.billing_state='unknown' THEN 1 ELSE 0 END AS billing_unknown_count,
    CASE WHEN a.status='completed' THEN COALESCE(a.image_count,0) ELSE 0 END AS image_count_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.input_characters,0) ELSE 0 END AS input_characters_sum,
    CASE WHEN a.status='completed' THEN COALESCE(a.audio_duration_ms,0) ELSE 0 END AS audio_duration_ms_sum,
    CASE WHEN a.status='completed' AND a.audio_duration_ms IS NOT NULL THEN 1 ELSE 0 END AS audio_duration_known_count
FROM target_attempt_observations a JOIN model_turn_observations t ON t.id=a.model_turn_id
WHERE a.backend_kind = 'worker';

CREATE VIEW stats_usage_run_recovery_source AS
SELECT
    run_id,
    CASE WHEN terminal AND NOT failed AND recovery_evidence THEN 1 ELSE 0 END AS recovered_request_count,
    CASE WHEN terminal AND (failed OR recovery_evidence OR complete_evidence) THEN 1 ELSE 0 END AS recovery_known_request_count
FROM (
    SELECT
        r.id AS run_id,
        CASE WHEN r.status IN ('completed','failed','waiting_client','superseded') AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) AND r.rejected_before_target=0 THEN 1 ELSE 0 END AS terminal,
        CASE WHEN r.status='failed' AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) AND r.rejected_before_target=0 THEN 1 ELSE 0 END AS failed,
        CASE WHEN EXISTS (
            SELECT 1
            FROM target_attempt_observations AS failed_attempt
            JOIN target_attempt_observations AS retry_attempt
              ON retry_attempt.model_turn_id = failed_attempt.model_turn_id
             AND retry_attempt.id <> failed_attempt.id
             AND retry_attempt.status = 'completed'
             AND retry_attempt.started_at >= failed_attempt.finished_at
            WHERE failed_attempt.run_id = r.id
              AND failed_attempt.status = 'failed'
              AND failed_attempt.finished_at IS NOT NULL
              AND retry_attempt.finished_at IS NOT NULL
              AND retry_attempt.finished_at <= r.finished_at
        ) THEN 1 ELSE 0 END AS recovery_evidence,
        CASE WHEN COALESCE(i.observation_gap, 1) = 0
              AND EXISTS (SELECT 1 FROM target_attempt_observations AS observed WHERE observed.run_id = r.id AND observed.started_at <= r.finished_at)
              AND NOT EXISTS (SELECT 1 FROM target_attempt_observations AS pending WHERE pending.run_id = r.id AND pending.status IN ('running','interrupted') AND pending.started_at <= r.finished_at)
             THEN 1 ELSE 0 END AS complete_evidence
    FROM inference_run_observations AS r
    LEFT JOIN interaction_observations AS i ON i.id = r.interaction_id
) AS facts;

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
    0 AS audio_duration_known_count
FROM inference_run_observations r
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
UNION ALL
SELECT
    'run' AS source_kind,
    r.id AS source_id,
    'provider' AS scope,
    p.provider_id AS identity,
    (r.started_at / 900000) * 900000 AS bucket_start,
    NULLIF(p.provider_id,'') AS entity_id,
    COALESCE(NULLIF(p.provider_name,''),p.provider_id) AS label,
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
    0 AS audio_duration_known_count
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
    NULLIF(w.worker_id,'') AS entity_id,
    COALESCE(NULLIF(w.worker_name,''),w.worker_id) AS label,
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
    0 AS audio_duration_known_count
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
    COALESCE(NULLIF(i.api_key_name,''),i.api_key_id) AS label,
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
    0 AS audio_duration_known_count
FROM inference_run_observations r
JOIN interaction_observations i ON i.id = r.interaction_id
JOIN stats_usage_run_recovery_source AS recovery ON recovery.run_id = r.id
WHERE i.api_key_id IS NOT NULL AND i.api_key_id <> ''
  AND r.status IN ('completed','failed','waiting_client','superseded')
  AND r.finished_at IS NOT NULL
  AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
  AND r.rejected_before_target = 0;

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
  AND t.route_id <> '';

CREATE VIEW stats_usage_rejection_source AS
SELECT
    'rejection' AS source_kind,
    r.id AS source_id,
    'global' AS scope,
    '' AS identity,
    (COALESCE(r.started_at,r.occurred_at) / 900000) * 900000 AS bucket_start,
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
    COALESCE(r.started_at,r.occurred_at) AS last_used_at,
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
    0 AS audio_duration_known_count
FROM rejected_request_observations r;

-- ---------------------------------------------------------------------------
-- 8. 重建全部契约、布尔、计费与 stats_usage_* 结转触发器
-- ---------------------------------------------------------------------------

CREATE TRIGGER models_contract_insert BEFORE INSERT ON models
WHEN NEW.balance NOT IN ('traffic_equalization', 'latency_preference')
    OR (NEW.default_thinking_level IS NOT NULL AND NEW.default_thinking_level NOT IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'))
    OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)
    OR (NEW.purpose IS NOT NULL AND (typeof(NEW.purpose) <> 'text' OR NEW.purpose NOT IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription')))
BEGIN SELECT RAISE(ABORT, 'invalid Route configuration'); END;

CREATE TRIGGER models_contract_update BEFORE UPDATE ON models
WHEN NEW.balance NOT IN ('traffic_equalization', 'latency_preference')
    OR (NEW.default_thinking_level IS NOT NULL AND NEW.default_thinking_level NOT IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'))
    OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)
    OR (NEW.purpose IS NOT NULL AND (typeof(NEW.purpose) <> 'text' OR NEW.purpose NOT IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription')))
BEGIN SELECT RAISE(ABORT, 'invalid Route configuration'); END;

CREATE TRIGGER model_backends_contract_insert BEFORE INSERT ON model_backends
WHEN NEW.priority IS NULL OR typeof(NEW.priority) <> 'integer' OR NEW.priority < -2147483648 OR NEW.priority > 2147483647
    OR typeof(NEW.target_retry_budget) <> 'integer' OR NEW.target_retry_budget < 0 OR NEW.target_retry_budget > 2147483647
    OR typeof(NEW.first_token_timeout_ms) <> 'integer' OR NEW.first_token_timeout_ms < 0
    OR typeof(NEW.target_cooldown_ms) <> 'integer' OR NEW.target_cooldown_ms < 0
    OR typeof(NEW.enabled) <> 'integer' OR NEW.enabled NOT IN (0, 1)
    OR typeof(NEW.config_mode) <> 'text' OR NEW.config_mode NOT IN ('shared', 'custom')
    OR typeof(NEW.backend_kind) <> 'text' OR NEW.backend_kind NOT IN ('provider', 'worker')
    OR (NEW.max_queue_wait_ms IS NOT NULL AND (typeof(NEW.max_queue_wait_ms) <> 'integer' OR NEW.max_queue_wait_ms < 0))
    OR CASE WHEN json_valid(NEW.thinking_level_map) THEN json_type(NEW.thinking_level_map) <> 'array' ELSE 1 END
    OR NOT (
        (
            NEW.backend_kind = 'provider'
            AND NEW.provider_id IS NOT NULL AND typeof(NEW.provider_id) = 'text'
            AND NEW.worker_id IS NULL
            AND NEW.worker_engine_id IS NULL
        )
        OR (
            NEW.backend_kind = 'worker'
            AND NEW.provider_id IS NULL
            AND NEW.worker_id IS NOT NULL AND typeof(NEW.worker_id) = 'text' AND length(trim(NEW.worker_id)) > 0
            AND NEW.worker_engine_id IS NOT NULL AND typeof(NEW.worker_engine_id) = 'text' AND length(trim(NEW.worker_engine_id)) > 0
        )
    )
BEGIN SELECT RAISE(ABORT, 'invalid Target configuration'); END;

CREATE TRIGGER model_backends_contract_update BEFORE UPDATE ON model_backends
WHEN NEW.priority IS NULL OR typeof(NEW.priority) <> 'integer' OR NEW.priority < -2147483648 OR NEW.priority > 2147483647
    OR typeof(NEW.target_retry_budget) <> 'integer' OR NEW.target_retry_budget < 0 OR NEW.target_retry_budget > 2147483647
    OR typeof(NEW.first_token_timeout_ms) <> 'integer' OR NEW.first_token_timeout_ms < 0
    OR typeof(NEW.target_cooldown_ms) <> 'integer' OR NEW.target_cooldown_ms < 0
    OR typeof(NEW.enabled) <> 'integer' OR NEW.enabled NOT IN (0, 1)
    OR typeof(NEW.config_mode) <> 'text' OR NEW.config_mode NOT IN ('shared', 'custom')
    OR typeof(NEW.backend_kind) <> 'text' OR NEW.backend_kind NOT IN ('provider', 'worker')
    OR (NEW.max_queue_wait_ms IS NOT NULL AND (typeof(NEW.max_queue_wait_ms) <> 'integer' OR NEW.max_queue_wait_ms < 0))
    OR CASE WHEN json_valid(NEW.thinking_level_map) THEN json_type(NEW.thinking_level_map) <> 'array' ELSE 1 END
    OR NOT (
        (
            NEW.backend_kind = 'provider'
            AND NEW.provider_id IS NOT NULL AND typeof(NEW.provider_id) = 'text'
            AND NEW.worker_id IS NULL
            AND NEW.worker_engine_id IS NULL
        )
        OR (
            NEW.backend_kind = 'worker'
            AND NEW.provider_id IS NULL
            AND NEW.worker_id IS NOT NULL AND typeof(NEW.worker_id) = 'text' AND length(trim(NEW.worker_id)) > 0
            AND NEW.worker_engine_id IS NOT NULL AND typeof(NEW.worker_engine_id) = 'text' AND length(trim(NEW.worker_engine_id)) > 0
        )
    )
BEGIN SELECT RAISE(ABORT, 'invalid Target configuration'); END;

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

CREATE TRIGGER stats_usage_credit AFTER INSERT ON stats_usage_checkpoints
BEGIN
INSERT INTO stats_usage_buckets (
    scope,
    identity,
    bucket_start,
    entity_id,
    label,
    request_count,
    terminal_request_count,
    failed_request_count,
    recovered_request_count,
    recovery_known_request_count,
    upstream_request_count,
    upstream_error_count,
    input_tokens_sum,
    input_tokens_known,
    output_tokens_sum,
    output_tokens_known,
    cache_read_tokens_sum,
    cache_read_tokens_known,
    cache_write_tokens_sum,
    cache_write_tokens_known,
    reasoning_tokens_sum,
    reasoning_tokens_known,
    duration_ms_sum,
    duration_ms_count,
    first_token_ms_sum,
    first_token_ms_count,
    successful_attempt_count,
    successful_output_known_count,
    successful_duration_known_count,
    successful_output_sum,
    successful_duration_sum,
    last_used_at,
    cost_custom_nanos,
    cost_usd_unconverted_nanos,
    cost_known_count,
    cost_unknown_count,
    payg_cost_custom_nanos,
    payg_cost_usd_unconverted_nanos,
    payg_cost_known_count,
    payg_cost_unknown_count,
    billing_custom_nanos,
    billing_usd_unconverted_nanos,
    billing_charged_count,
    billing_unknown_count,
    image_count_sum,
    input_characters_sum,
    audio_duration_ms_sum,
    audio_duration_known_count
) VALUES (
    NEW.scope,
    NEW.identity,
    NEW.bucket_start,
    NEW.entity_id,
    NEW.label,
    NEW.request_count,
    NEW.terminal_request_count,
    NEW.failed_request_count,
    NEW.recovered_request_count,
    NEW.recovery_known_request_count,
    NEW.upstream_request_count,
    NEW.upstream_error_count,
    NEW.input_tokens_sum,
    NEW.input_tokens_known,
    NEW.output_tokens_sum,
    NEW.output_tokens_known,
    NEW.cache_read_tokens_sum,
    NEW.cache_read_tokens_known,
    NEW.cache_write_tokens_sum,
    NEW.cache_write_tokens_known,
    NEW.reasoning_tokens_sum,
    NEW.reasoning_tokens_known,
    NEW.duration_ms_sum,
    NEW.duration_ms_count,
    NEW.first_token_ms_sum,
    NEW.first_token_ms_count,
    NEW.successful_attempt_count,
    NEW.successful_output_known_count,
    NEW.successful_duration_known_count,
    NEW.successful_output_sum,
    NEW.successful_duration_sum,
    NEW.last_used_at,
    NEW.cost_custom_nanos,
    NEW.cost_usd_unconverted_nanos,
    NEW.cost_known_count,
    NEW.cost_unknown_count,
    NEW.payg_cost_custom_nanos,
    NEW.payg_cost_usd_unconverted_nanos,
    NEW.payg_cost_known_count,
    NEW.payg_cost_unknown_count,
    NEW.billing_custom_nanos,
    NEW.billing_usd_unconverted_nanos,
    NEW.billing_charged_count,
    NEW.billing_unknown_count,
    NEW.image_count_sum,
    NEW.input_characters_sum,
    NEW.audio_duration_ms_sum,
    NEW.audio_duration_known_count
) ON CONFLICT (scope, identity, bucket_start) DO UPDATE SET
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
    audio_duration_known_count = audio_duration_known_count - OLD.audio_duration_known_count
WHERE scope = OLD.scope AND identity = OLD.identity AND bucket_start = OLD.bucket_start;
DELETE FROM stats_usage_buckets
WHERE scope = OLD.scope AND identity = OLD.identity AND bucket_start = OLD.bucket_start
    AND request_count = 0 AND terminal_request_count = 0 AND failed_request_count = 0
    AND recovered_request_count = 0 AND recovery_known_request_count = 0
    AND upstream_request_count = 0 AND upstream_error_count = 0 AND input_tokens_sum = 0
    AND input_tokens_known = 0 AND output_tokens_sum = 0 AND output_tokens_known = 0
    AND cache_read_tokens_sum = 0 AND cache_read_tokens_known = 0 AND cache_write_tokens_sum = 0
    AND cache_write_tokens_known = 0 AND reasoning_tokens_sum = 0 AND reasoning_tokens_known = 0
    AND duration_ms_sum = 0 AND duration_ms_count = 0 AND first_token_ms_sum = 0
    AND first_token_ms_count = 0 AND successful_attempt_count = 0
    AND successful_output_known_count = 0 AND successful_duration_known_count = 0
    AND successful_output_sum = 0 AND successful_duration_sum = 0 AND cost_custom_nanos = 0
    AND cost_usd_unconverted_nanos = 0 AND cost_known_count = 0 AND cost_unknown_count = 0
    AND payg_cost_custom_nanos = 0 AND payg_cost_usd_unconverted_nanos = 0
    AND payg_cost_known_count = 0 AND payg_cost_unknown_count = 0 AND billing_custom_nanos = 0
    AND billing_usd_unconverted_nanos = 0 AND billing_charged_count = 0
    AND billing_unknown_count = 0 AND image_count_sum = 0 AND input_characters_sum = 0
    AND audio_duration_ms_sum = 0 AND audio_duration_known_count = 0;
END;

CREATE TRIGGER stats_usage_delta AFTER UPDATE ON stats_usage_checkpoints
BEGIN
INSERT INTO stats_usage_buckets (
    scope,
    identity,
    bucket_start,
    entity_id,
    label,
    request_count,
    terminal_request_count,
    failed_request_count,
    recovered_request_count,
    recovery_known_request_count,
    upstream_request_count,
    upstream_error_count,
    input_tokens_sum,
    input_tokens_known,
    output_tokens_sum,
    output_tokens_known,
    cache_read_tokens_sum,
    cache_read_tokens_known,
    cache_write_tokens_sum,
    cache_write_tokens_known,
    reasoning_tokens_sum,
    reasoning_tokens_known,
    duration_ms_sum,
    duration_ms_count,
    first_token_ms_sum,
    first_token_ms_count,
    successful_attempt_count,
    successful_output_known_count,
    successful_duration_known_count,
    successful_output_sum,
    successful_duration_sum,
    last_used_at,
    cost_custom_nanos,
    cost_usd_unconverted_nanos,
    cost_known_count,
    cost_unknown_count,
    payg_cost_custom_nanos,
    payg_cost_usd_unconverted_nanos,
    payg_cost_known_count,
    payg_cost_unknown_count,
    billing_custom_nanos,
    billing_usd_unconverted_nanos,
    billing_charged_count,
    billing_unknown_count,
    image_count_sum,
    input_characters_sum,
    audio_duration_ms_sum,
    audio_duration_known_count
) VALUES (
    NEW.scope,
    NEW.identity,
    NEW.bucket_start,
    NEW.entity_id,
    NEW.label,
    NEW.request_count,
    NEW.terminal_request_count,
    NEW.failed_request_count,
    NEW.recovered_request_count,
    NEW.recovery_known_request_count,
    NEW.upstream_request_count,
    NEW.upstream_error_count,
    NEW.input_tokens_sum,
    NEW.input_tokens_known,
    NEW.output_tokens_sum,
    NEW.output_tokens_known,
    NEW.cache_read_tokens_sum,
    NEW.cache_read_tokens_known,
    NEW.cache_write_tokens_sum,
    NEW.cache_write_tokens_known,
    NEW.reasoning_tokens_sum,
    NEW.reasoning_tokens_known,
    NEW.duration_ms_sum,
    NEW.duration_ms_count,
    NEW.first_token_ms_sum,
    NEW.first_token_ms_count,
    NEW.successful_attempt_count,
    NEW.successful_output_known_count,
    NEW.successful_duration_known_count,
    NEW.successful_output_sum,
    NEW.successful_duration_sum,
    NEW.last_used_at,
    NEW.cost_custom_nanos,
    NEW.cost_usd_unconverted_nanos,
    NEW.cost_known_count,
    NEW.cost_unknown_count,
    NEW.payg_cost_custom_nanos,
    NEW.payg_cost_usd_unconverted_nanos,
    NEW.payg_cost_known_count,
    NEW.payg_cost_unknown_count,
    NEW.billing_custom_nanos,
    NEW.billing_usd_unconverted_nanos,
    NEW.billing_charged_count,
    NEW.billing_unknown_count,
    NEW.image_count_sum,
    NEW.input_characters_sum,
    NEW.audio_duration_ms_sum,
    NEW.audio_duration_known_count
) ON CONFLICT (scope, identity, bucket_start) DO UPDATE SET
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
    label = excluded.label,
    last_used_at = MAX(stats_usage_buckets.last_used_at, excluded.last_used_at);
END;

CREATE TRIGGER stats_usage_turn_insert
AFTER INSERT ON model_turn_observations
BEGIN
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_turn_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
END;

CREATE TRIGGER stats_usage_turn_reclaim AFTER DELETE ON model_turn_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'turn' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_turn_update
AFTER UPDATE OF id, route_id, model_display_name, api_key_id, api_key_name, started_at, finished_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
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
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_turn_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
END;

CREATE TRIGGER stats_usage_attempt_insert
AFTER INSERT ON target_attempt_observations
BEGIN
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_attempt_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
DELETE FROM stats_usage_checkpoints
WHERE source_kind = 'run' AND source_id = NEW.run_id
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_run_source AS s WHERE s.source_id = NEW.run_id
  );
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_run_source
WHERE source_id = NEW.run_id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
END;

CREATE TRIGGER stats_usage_attempt_reclaim AFTER DELETE ON target_attempt_observations
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'attempt' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_usage_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
    OR OLD.model_turn_id IS NOT NEW.model_turn_id
    OR OLD.run_id IS NOT NEW.run_id
    OR OLD.backend_kind IS NOT NEW.backend_kind
    OR OLD.provider_id IS NOT NEW.provider_id
    OR OLD.provider_name IS NOT NEW.provider_name
    OR OLD.worker_id IS NOT NEW.worker_id
    OR OLD.worker_name IS NOT NEW.worker_name
    OR OLD.engine_id IS NOT NEW.engine_id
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
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_attempt_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
DELETE FROM stats_usage_checkpoints
WHERE source_kind = 'run' AND source_id = NEW.run_id
  AND (scope, identity, bucket_start) NOT IN (
    SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_run_source AS s WHERE s.source_id = NEW.run_id
  );
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_run_source
WHERE source_id = NEW.run_id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
END;

CREATE TRIGGER stats_usage_run_insert
AFTER INSERT ON inference_run_observations
BEGIN
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_run_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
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
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_run_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
END;

CREATE TRIGGER stats_usage_rejection_insert
AFTER INSERT ON rejected_request_observations
BEGIN
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_rejection_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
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
INSERT INTO stats_usage_checkpoints (
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
)
SELECT
    source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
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
    audio_duration_ms_sum, audio_duration_known_count
FROM stats_usage_rejection_source
WHERE source_id = NEW.id
ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
    (
        entity_id, label, request_count, terminal_request_count, failed_request_count,
        recovered_request_count, recovery_known_request_count, upstream_request_count,
        upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
        output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
        cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
        duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
        successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos,
        payg_cost_usd_unconverted_nanos, payg_cost_known_count, payg_cost_unknown_count,
        billing_custom_nanos, billing_usd_unconverted_nanos, billing_charged_count,
        billing_unknown_count, image_count_sum, input_characters_sum, audio_duration_ms_sum,
        audio_duration_known_count
    ) = (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.upstream_request_count,
        excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
        excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
        excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
        excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
        excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
        excluded.first_token_ms_sum, excluded.first_token_ms_count,
        excluded.successful_attempt_count, excluded.successful_output_known_count,
        excluded.successful_duration_known_count, excluded.successful_output_sum,
        excluded.successful_duration_sum, excluded.last_used_at, excluded.cost_custom_nanos,
        excluded.cost_usd_unconverted_nanos, excluded.cost_known_count, excluded.cost_unknown_count,
        excluded.payg_cost_custom_nanos, excluded.payg_cost_usd_unconverted_nanos,
        excluded.payg_cost_known_count, excluded.payg_cost_unknown_count,
        excluded.billing_custom_nanos, excluded.billing_usd_unconverted_nanos,
        excluded.billing_charged_count, excluded.billing_unknown_count, excluded.image_count_sum,
        excluded.input_characters_sum, excluded.audio_duration_ms_sum,
        excluded.audio_duration_known_count
    )
WHERE (
    stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
    stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
    stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
    stats_usage_checkpoints.recovery_known_request_count,
    stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
    stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
    stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
    stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
    stats_usage_checkpoints.cache_write_tokens_sum,
    stats_usage_checkpoints.cache_write_tokens_known, stats_usage_checkpoints.reasoning_tokens_sum,
    stats_usage_checkpoints.reasoning_tokens_known, stats_usage_checkpoints.duration_ms_sum,
    stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.first_token_ms_sum,
    stats_usage_checkpoints.first_token_ms_count, stats_usage_checkpoints.successful_attempt_count,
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
    stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count
) IS NOT (
    excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
    excluded.failed_request_count, excluded.recovered_request_count,
    excluded.recovery_known_request_count, excluded.upstream_request_count,
    excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
    excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
    excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
    excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum,
    excluded.reasoning_tokens_known, excluded.duration_ms_sum, excluded.duration_ms_count,
    excluded.first_token_ms_sum, excluded.first_token_ms_count, excluded.successful_attempt_count,
    excluded.successful_output_known_count, excluded.successful_duration_known_count,
    excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
    excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
    excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
    excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
    excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
    excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
    excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
    excluded.audio_duration_ms_sum, excluded.audio_duration_known_count
);
END;

CREATE TRIGGER stats_model_breakdown_debit
AFTER DELETE ON stats_model_breakdown_checkpoints
WHEN CASE OLD.source_kind
    WHEN 'attempt' THEN EXISTS (SELECT 1 FROM target_attempt_observations WHERE id = OLD.source_id)
    ELSE EXISTS (SELECT 1 FROM model_turn_observations WHERE id = OLD.source_id)
END
BEGIN
    UPDATE stats_model_breakdown_buckets
    SET request_count = request_count - OLD.request_count,
        input_tokens_sum = input_tokens_sum - OLD.input_tokens_sum,
        input_tokens_known = input_tokens_known - OLD.input_tokens_known,
        output_tokens_sum = output_tokens_sum - OLD.output_tokens_sum,
        output_tokens_known = output_tokens_known - OLD.output_tokens_known,
        cache_read_tokens_sum = cache_read_tokens_sum - OLD.cache_read_tokens_sum,
        cache_read_tokens_known = cache_read_tokens_known - OLD.cache_read_tokens_known,
        cache_write_tokens_sum = cache_write_tokens_sum - OLD.cache_write_tokens_sum,
        cache_write_tokens_known = cache_write_tokens_known - OLD.cache_write_tokens_known
    WHERE filter_scope = OLD.filter_scope
      AND filter_id = OLD.filter_id
      AND model_kind = OLD.model_kind
      AND bucket_start = OLD.bucket_start
      AND provider_id = OLD.provider_id
      AND model_key = OLD.model_key;
    DELETE FROM stats_model_breakdown_buckets
    WHERE filter_scope = OLD.filter_scope
      AND filter_id = OLD.filter_id
      AND model_kind = OLD.model_kind
      AND bucket_start = OLD.bucket_start
      AND provider_id = OLD.provider_id
      AND model_key = OLD.model_key
      AND request_count <= 0
      AND input_tokens_known <= 0
      AND output_tokens_known <= 0
      AND cache_read_tokens_known <= 0
      AND cache_write_tokens_known <= 0;
END;

CREATE TRIGGER stats_model_breakdown_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN NEW.status = 'completed' OR (NEW.status = 'failed' AND NEW.error_source = 'upstream')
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

CREATE TRIGGER stats_model_breakdown_attempt_update
AFTER UPDATE OF id, model_turn_id, backend_kind, provider_id, worker_id, upstream_model, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.model_turn_id IS NOT NEW.model_turn_id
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

CREATE TRIGGER stats_model_breakdown_attempt_reclaim
AFTER DELETE ON target_attempt_observations
BEGIN
    DELETE FROM stats_model_breakdown_checkpoints
    WHERE source_kind = 'attempt' AND source_id = OLD.id;
END;
