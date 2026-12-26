-- ============================================================================
-- StraviaPlatform CE — Clean-Slate PostgreSQL 18 Baseline Schema (v2 / Item #359 + #361)
-- ============================================================================
--
-- Source Baseline Audited : origin/dev @ d1b661978 (docs/database/postgres.sql:
--                           114 legacy tables, 10 views, 37 triggers, 30 functions,
--                           140 indexes, 5 NOT VALID constraints, 106 migrations)
-- Target Engine           : PostgreSQL 18.x (Server & Desktop Embedded Sidecar)
-- Cluster Locale Contract : --encoding=UTF8 --locale-provider=builtin
--                           --builtin-locale=C.UTF-8
--                           (PG 17/18 builtin C.UTF-8: zero ICU dependency,
--                            identical sort/casefold behavior across Linux,
--                            macOS, and Windows)
--
-- Schema Guarantees (Hard Contracts):
--   * 94 logical core tables (93 Phase 1 active tables: 86 retained/merged/upgraded
--     from 114 legacy tables + 7 active new PG-native / multi-replica / billing /
--     rollup tables; plus 1 [RESERVED] unified append-only `audit_events` table)
--     + 1 sequence (`vendor_plugin_check_seq`).
--   * 17 declarative RANGE-partitioned parent tables (12 daily `partition_day`
--     tables + 5 monthly `TIMESTAMPTZ` tables including `audit_events`); child
--     partitions are created and detached O(1) by `stravia-db::partitions`
--     (no DEFAULT partitions).
--   * 0 triggers (all 37 legacy billing/stats/GC/immutability triggers removed).
--   * 0 views (all 10 legacy stats/owner workaround views removed).
--   * 0 PL/pgSQL functions (all 30 legacy trigger helper functions removed).
--   * 0 NOT VALID constraints (all 5 legacy NOT VALID checks promoted to valid).
--   * 0 redundant duplicate or leftmost-prefix B-tree indexes.
--   * 0 un-isolated hardcoded advisory locks or table locks in SQL.
--   * 0 third-party external extensions; standard Tier 1 official PostgreSQL 18
--     contrib extensions required in schema: `btree_gin`, `btree_gist`, `pg_trgm`
--     (`pg_stat_statements` and `pg_prewarm` are enabled via server configuration /
--     `shared_preload_libraries` or created on demand at runtime; all PostgreSQL
--     License and bundled in the Phase 0 desktop slim PG 18 sidecar).
--   * Phase 2+ multi-project external user / wallet / unified audit reservations
--     (Item #361) are explicitly marked `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]`
--     and maintain zero awareness of EE tables (`projects` carries NO `ee_user_pools`
--     FK and NO `user_pool_id` column).
--
-- PostgreSQL 18 Feature Adoption Notes (marked `-- [PG 18]` inline):
--   1. `uuidv7()` — native RFC 9562 time-ordered UUIDv7 defaults on internal
--      high-insert tables (`ephemeral_auth_flows`, `billing_entries`,
--      `provider_allowance_samples`, `model_changes`, `audit_events`) for B-tree
--      leaf locality. Verified natively on PostgreSQL 18.7.
--   2. `GENERATED ALWAYS AS (...) VIRTUAL` — PG 18 default virtual generated
--      columns (zero disk/WAL overhead; no indexes placed on virtual columns)
--      on `usage_rollups_15m.total_tokens`, `worker_model_download_jobs.progress_permille`,
--      and `artifacts.is_staged`. Verified natively on PostgreSQL 18.7.
--   3. Builtin `C.UTF-8` collation & PG 18 B-tree Skip Scan — eliminates OS
--      collation drift and reduces secondary index count on composite B-trees.
--   4. Valid catalog `NOT NULL` & `CHECK` constraints — 0 `NOT VALID` entries.
--   5. `RETURNING OLD / NEW` — used by Rust stores on hot atomic transitions
--      (`spend_ledgers`, `providers`, `workers`, `artifacts`,
--      `vendor_atomic_provider_fences`) and `MERGE INTO ... RETURNING merge_action(),
--      OLD.*, NEW.*` to eliminate pre-read SELECTs. Verified natively on PostgreSQL 18.7.
--   6. `WITHOUT OVERLAPS` — ADOPTED in `0001_baseline.sql` via official `btree_gist`
--      contrib on `provider_cost_plans` (`UNIQUE (provider_id, effective_range
--      WITHOUT OVERLAPS)`) and `provider_allowance_suspensions` (`UNIQUE NULLS NOT
--      DISTINCT (provider_id, model_id, effective_range WITHOUT OVERLAPS)`),
--      enforcing non-overlapping half-open `[t1, t2)` windows while permitting
--      adjacent intervals `[t1, t2)` & `[t2, t3)`. Verified natively on PG 18.7.
--   7. P0/P1 Native Performance Optimizations — `INCLUDE` covering indexes with
--      HOT-update protection (`api_keys`, `projects`), composite GIN
--      `(principal, ...)` via `btree_gin` with `gin_pending_list_limit = 512`,
--      `SET STORAGE EXTERNAL` strictly on verified pre-compressed BYTEA columns,
--      `BRIN (pages_per_range = 32, autosummarize = on)`, `toast_tuple_target = 128`
--      on wide hot tables, `CREATE STATISTICS` (`dependencies, ndistinct`), and
--      `SET STATISTICS 1000` on skewed join/filter columns. Verified on PG 18.7.
--
-- Schema Namespaces & Future Seams:
--   * CE owns `public` (or isolated test schema via `search_path`).
--   * EE owns `ee_*` tables via `HostSchemaExtension` + `_stravia_ee_migrations`
--     (ADR-0110 dual ledger preserved).
--   * Future `stravia_memory.*` schema is reserved and never touched by CE DDL.
-- ============================================================================


-- ============================================================================
-- SECTION 0: OFFICIAL POSTGRESQL 18 CONTRIB EXTENSIONS (TIER 1 STANDARD)
-- ============================================================================
-- Zero third-party external extensions. These three official PG 18 contrib
-- extensions (PostgreSQL License) are standard dependencies bundled in both
-- server PG 18 and the Phase 0 desktop slim PG 18 sidecar.
-- (`pg_stat_statements` and `pg_prewarm` are enabled via server configuration /
-- `shared_preload_libraries` or created on demand at runtime.)
CREATE EXTENSION IF NOT EXISTS btree_gin;
CREATE EXTENSION IF NOT EXISTS btree_gist;
CREATE EXTENSION IF NOT EXISTS pg_trgm;


-- ============================================================================
-- SECTION 1: PLATFORM CONTROL, INSTANCE WINDOW & MULTI-REPLICA COORDINATION
-- (6 tables: settings, replica_leases, instance_window_state,
--  instance_window_counts, instance_window_minute_buckets, rpm_window_counters)
-- ============================================================================

CREATE TABLE settings (
    name        TEXT        PRIMARY KEY,
    value       TEXT        NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Unified multi-replica liveness lease table shared by CE (`recover_after_restart`,
-- `recover_public_executions`, `worker_replica_routes`) and EE (`ee_worker_slots`,
-- `ee_js_sessions`, `ee_membership_ops`) via `stravia-db::ReplicaLease`.
CREATE TABLE replica_leases (
    replica_id      TEXT        PRIMARY KEY CHECK (length(btrim(replica_id)) > 0),
    role            TEXT        NOT NULL    CHECK (role IN ('gateway', 'desktop', 'worker_hub')),
    hostname        TEXT,
    internal_addr   TEXT,
    started_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL,
    metadata        JSONB       NOT NULL DEFAULT '{}'::jsonb
                                CHECK (jsonb_typeof(metadata) = 'object')
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

CREATE INDEX idx_replica_leases_expires
    ON replica_leases (expires_at);

-- Replaces `instance_window_clock`. Serves as the per-instance monotonic clock
-- and row-level serialization anchor (`SELECT ... FOR UPDATE`) in Enforce mode.
CREATE TABLE instance_window_state (
    instance_id     TEXT        PRIMARY KEY CHECK (length(btrim(instance_id)) > 0),
    last_clock_at   TIMESTAMPTZ NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

-- Protected non-recomputable historical counter (ADR-0118).
-- Preserves exact cumulative millisecond baseline for strict 10,000/24h Enforce
-- mode and lossless migration from legacy `instance_window_counts`.
CREATE TABLE instance_window_counts (
    instance_id TEXT        NOT NULL,
    started_at  TIMESTAMPTZ NOT NULL,
    cumulative  BIGINT      NOT NULL CHECK (cumulative > 0),
    PRIMARY KEY (instance_id, started_at),
    UNIQUE (instance_id, cumulative)
);

-- 8-shard per-minute low-contention counter for high-concurrency CountOnly and
-- pre-threshold Enforce fast path (avoids single-row lock contention on
-- `instance_window_state` until rolling 24h count approaches the hard limit).
CREATE TABLE instance_window_minute_buckets (
    instance_id     TEXT        NOT NULL,
    bucket_minute   TIMESTAMPTZ NOT NULL,
    shard           SMALLINT    NOT NULL CHECK (shard BETWEEN 0 AND 7),
    request_count   BIGINT      NOT NULL DEFAULT 0 CHECK (request_count >= 0),
    PRIMARY KEY (instance_id, bucket_minute, shard)
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

-- Multi-replica shared RPM fixed/sliding window counters (replaces mandatory
-- Redis for multi-replica RPM enforcement). UNLOGGED eliminates WAL overhead;
-- crash-reset of 60s rate-limit windows is fail-open and acceptable.
-- Scope semantics:
--   1 = api_key              (subject_id = api_key_id)
--   2 = project              (subject_id = project_id)
--   3 = user                 (developer/backoffice operator user_id ONLY)
--   4 = end_user_in_project  [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]
--                            (structured project-scoped key derived via PrincipalScope)
--   5 = end_user_in_pool     [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]
--                            (structured pool-scoped key derived via PrincipalScope)
-- Hard Rule: External end-users MUST NEVER use unscoped global `scope = 3`
-- (bare `user_id`); they MUST always carry an explicit project (4) or pool (5) boundary.
CREATE UNLOGGED TABLE rpm_window_counters (
    scope           SMALLINT    NOT NULL CHECK (scope IN (1, 2, 3, 4, 5)),
    subject_id      TEXT        NOT NULL CHECK (length(btrim(subject_id)) > 0),
    window_start    TIMESTAMPTZ NOT NULL,
    request_count   INTEGER     NOT NULL DEFAULT 0 CHECK (request_count >= 0),
    PRIMARY KEY (scope, subject_id, window_start)
);

CREATE INDEX idx_rpm_window_counters_window_start
    ON rpm_window_counters (window_start);


-- ============================================================================
-- SECTION 2: IDENTITY & ACCESS CONTROL
-- (8 tables here + project_models & agent_definition_configs after `models` = 10)
-- ============================================================================

CREATE TABLE admin_identity (
    singleton_id        SMALLINT    PRIMARY KEY CHECK (singleton_id = 1),
    username            TEXT        UNIQUE,
    password_hash       TEXT,
    jwt_secret          TEXT        NOT NULL,
    credential_revision BIGINT      NOT NULL DEFAULT 1 CHECK (credential_revision > 0),
    CHECK ((username IS NULL) = (password_hash IS NULL))
);

CREATE TABLE admin_sessions (
    id                  TEXT        PRIMARY KEY,
    identity_id         SMALLINT    NOT NULL DEFAULT 1 CHECK (identity_id = 1)
                                    REFERENCES admin_identity(singleton_id) ON DELETE CASCADE,
    credential_revision BIGINT      NOT NULL,
    refresh_hash        TEXT        NOT NULL UNIQUE,
    expires_at          TIMESTAMPTZ NOT NULL,
    revoked             BOOLEAN     NOT NULL DEFAULT FALSE
);

CREATE INDEX idx_admin_sessions_active_expiry
    ON admin_sessions (expires_at)
    WHERE NOT revoked;

-- CE stays strictly EE-agnostic: `projects` MUST NOT carry any `user_pool_id`
-- column or FK pointing to EE `ee_user_pools` (bindings live solely in EE).
-- [PG 18 P0] `PRIMARY KEY (id) INCLUDE (...)` serves hot-path auth/quota reads via
-- Index Only Scan (Heap Fetches: 0) with zero duplicate index and full FK support
-- (`REFERENCES projects(id)` verified on PG 18.7). Mutable/wide metadata columns
-- (`name`, `description`, `feature_overrides_json`, `icon`, `updated_at`) stay out
-- of `INCLUDE` to preserve HOT updates; `toast_tuple_target = 128` moves wide JSONB
-- / base64 PNG icons out-of-line early.
CREATE TABLE projects (
    id                      TEXT        NOT NULL,
    -- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] Neutral tenant boundary.
    tenant_id               TEXT        NOT NULL DEFAULT 'default'
                                        CHECK (length(btrim(tenant_id)) > 0),
    name                    TEXT        NOT NULL,
    description             TEXT        NOT NULL DEFAULT '',
    is_default              BOOLEAN     NOT NULL DEFAULT FALSE,
    is_enabled              BOOLEAN     NOT NULL DEFAULT TRUE,
    rpm_limit               INTEGER     CHECK (rpm_limit IS NULL OR rpm_limit > 0),
    spend_limit_nanos       BIGINT      CHECK (spend_limit_nanos IS NULL OR spend_limit_nanos > 0),
    allow_all_models        BOOLEAN     NOT NULL DEFAULT TRUE,
    feature_overrides_json  JSONB       NOT NULL DEFAULT '{}'::jsonb
                                        CHECK (jsonb_typeof(feature_overrides_json) = 'object'),
    icon                    TEXT        NOT NULL DEFAULT 'orbit'
                                        CHECK (
                                            icon IN ('orbit', 'folder', 'box', 'code', 'rocket', 'globe', 'layers', 'flask-conical')
                                            OR (substr(icon, 1, 22) = 'data:image/png;base64,' AND length(icon) BETWEEN 23 AND 32768)
                                        ),
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (id) INCLUDE (tenant_id, is_enabled, rpm_limit, spend_limit_nanos, allow_all_models)
) WITH (
    fillfactor = 90,
    toast_tuple_target = 128
);

CREATE UNIQUE INDEX idx_projects_single_default
    ON projects (tenant_id)
    WHERE is_default = TRUE;

-- [PG 18 P0] Single covering unique index `uq_api_keys_token` replaces plain
-- `UNIQUE (token)` with zero duplicate index, serving hot-path bearer auth via
-- Index Only Scan (Heap Fetches: 0). `updated_at` and non-hot columns are excluded
-- from `INCLUDE` to preserve HOT updates. No large JSONB column -> no
-- `toast_tuple_target = 128`.
CREATE TABLE api_keys (
    id                              TEXT        PRIMARY KEY,
    token                           TEXT        NOT NULL,
    name                            TEXT        NOT NULL,
    project_id                      TEXT        NOT NULL DEFAULT 'default'
                                                REFERENCES projects(id) ON DELETE RESTRICT,
    owner_user_id                   TEXT,
    is_enabled                      BOOLEAN     NOT NULL DEFAULT TRUE,
    transparent_injection_enabled   BOOLEAN     NOT NULL DEFAULT FALSE,
    history_recall_enabled          BOOLEAN     NOT NULL DEFAULT FALSE,
    rpm_limit                       INTEGER     CHECK (rpm_limit IS NULL OR rpm_limit > 0),
    spend_limit_nanos               BIGINT      CHECK (spend_limit_nanos IS NULL OR spend_limit_nanos > 0),
    expires_at                      TIMESTAMPTZ,
    created_at                      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT uq_api_keys_token UNIQUE (token) INCLUDE (
        id, project_id, owner_user_id, is_enabled, rpm_limit, spend_limit_nanos, expires_at
    )
);

-- Replaces legacy `idx_api_keys_project_id` + case-insensitive name uniqueness scan;
-- legacy duplicate `idx_api_keys_token` is dropped (covered by `uq_api_keys_token`).
CREATE UNIQUE INDEX idx_api_keys_project_name_lower
    ON api_keys (project_id, lower(btrim(name)));

CREATE INDEX idx_api_keys_owner_user_id
    ON api_keys (owner_user_id)
    WHERE owner_user_id IS NOT NULL;

CREATE TABLE cli_grants (
    id                  TEXT        PRIMARY KEY,
    auth_mode           TEXT        NOT NULL,
    user_id             TEXT        NOT NULL,
    credential_revision BIGINT      NOT NULL,
    default_project_id  TEXT        NOT NULL,
    token_hash          TEXT        NOT NULL UNIQUE,
    code_challenge      TEXT,
    redirect_uri        TEXT,
    expires_at          TIMESTAMPTZ NOT NULL,
    revoked_at          TIMESTAMPTZ,
    refresh_hash        TEXT,
    issued_at           TIMESTAMPTZ,
    access_expires_at   TIMESTAMPTZ,
    CHECK ((code_challenge IS NULL) = (redirect_uri IS NULL))
);

CREATE INDEX idx_cli_grants_active_expiry
    ON cli_grants (expires_at)
    WHERE revoked_at IS NULL;

CREATE UNIQUE INDEX idx_cli_grants_refresh
    ON cli_grants (refresh_hash)
    WHERE refresh_hash IS NOT NULL;

CREATE TABLE user_rpm_limits (
    user_id     TEXT    PRIMARY KEY,
    rpm_limit   INTEGER CHECK (rpm_limit IS NULL OR rpm_limit > 0)
);

CREATE TABLE agent_definition_revisions (
    definition_id   TEXT        NOT NULL,
    slug            TEXT        NOT NULL,
    version         BIGINT      NOT NULL CHECK (version > 0),
    spec_hash       TEXT        NOT NULL,
    spec_json       JSONB       NOT NULL CHECK (jsonb_typeof(spec_json) = 'object'),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (definition_id, version),
    UNIQUE (slug, version)
    -- Legacy duplicate `idx_agent_definition_revisions_slug` dropped (covered by UNIQUE (slug, version)).
);

-- Replaces single-instance in-memory `StepUpApproval` (300s TTL) and
-- `DeviceFlow` (600s TTL) for multi-replica horizontal safety.
CREATE TABLE ephemeral_auth_flows (
    -- [PG 18] Native RFC 9562 time-ordered UUIDv7 default.
    id              UUID        PRIMARY KEY DEFAULT uuidv7(),
    flow_kind       TEXT        NOT NULL CHECK (flow_kind IN ('cli_step_up', 'cli_device_flow')),
    lookup_key_hash TEXT        NOT NULL UNIQUE,
    user_code       TEXT,
    state           TEXT        NOT NULL CHECK (state IN ('pending', 'approved', 'denied', 'consumed', 'expired')),
    payload_json    JSONB       NOT NULL CHECK (jsonb_typeof(payload_json) = 'object'),
    expires_at      TIMESTAMPTZ NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (flow_kind <> 'cli_device_flow' OR user_code IS NOT NULL)
);

CREATE UNIQUE INDEX idx_ephemeral_auth_flows_user_code
    ON ephemeral_auth_flows (user_code)
    WHERE user_code IS NOT NULL AND state = 'pending';

CREATE INDEX idx_ephemeral_auth_flows_expires
    ON ephemeral_auth_flows (expires_at);


-- ============================================================================
-- SECTION 3: CATALOG, PROVIDERS, ROUTING, ALLOWANCE & WORKERS
-- (24 catalog/provider/worker tables + 2 identity/model join tables = 26 here)
-- ============================================================================

-- Hot transitions (`credential_status`, `revision`) use PG 18 `RETURNING OLD, NEW`.
-- Absorbs legacy `provider_allowance_guards` (`guarded_allowance_keys`) and
-- `vendor_data_recovery` (`vendor_recovery_kinds`).
CREATE TABLE providers (
    id                      TEXT        PRIMARY KEY,
    name                    TEXT        NOT NULL,
    vendor                  TEXT,
    protocol                TEXT        NOT NULL,
    base_url                TEXT        NOT NULL,
    preset_key              TEXT,
    channel                 TEXT,
    models_source           TEXT,
    static_models           TEXT,
    api_key                 TEXT        NOT NULL,
    auth_mode               TEXT        NOT NULL DEFAULT 'apikey'
                                        CHECK (auth_mode IN ('apikey', 'oauth')),
    access_token            TEXT,
    refresh_token           TEXT,
    expires_at              TIMESTAMPTZ,
    last_test_success       BOOLEAN,
    last_test_at            TIMESTAMPTZ,
    is_enabled              BOOLEAN     NOT NULL DEFAULT TRUE,
    priority                INTEGER     NOT NULL DEFAULT 0,
    adapter_credentials     JSONB       NOT NULL DEFAULT '{}'::jsonb
                                        CHECK (jsonb_typeof(adapter_credentials) = 'object'),
    vendor_options          JSONB       NOT NULL DEFAULT '{}'::jsonb
                                        CHECK (jsonb_typeof(vendor_options) = 'object'),
    credential_status       TEXT        NOT NULL DEFAULT 'ok'
                                        CHECK (credential_status IN ('ok', 'invalid')),
    credential_invalid_at   TIMESTAMPTZ,
    revision                BIGINT      NOT NULL DEFAULT 0,
    proxy_mode              TEXT        NOT NULL DEFAULT 'system'
                                        CHECK (length(btrim(proxy_mode)) > 0),
    guarded_allowance_keys  TEXT[]      NOT NULL DEFAULT '{}',
    vendor_recovery_kinds   TEXT[]      NOT NULL DEFAULT '{}'
                                        CHECK (vendor_recovery_kinds <@ ARRAY['options', 'credentials', 'models']::text[]),
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT now()
) WITH (
    fillfactor = 85,
    toast_tuple_target = 128
);

-- Eliminates legacy `pg_advisory_xact_lock(hashtextextended('providers:name', ...))`
-- and full-table name collision scans in `storage/postgres/providers.rs:18`.
CREATE UNIQUE INDEX idx_providers_name_lower
    ON providers (lower(btrim(name)));

CREATE TABLE provider_oauth_credentials (
    provider_id     TEXT        PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    connection_id   TEXT        NOT NULL UNIQUE,
    driver_key      TEXT        NOT NULL DEFAULT '',
    scheme          TEXT        NOT NULL DEFAULT '',
    access_token    TEXT        NOT NULL DEFAULT '',
    refresh_token   TEXT,
    expires_at      TIMESTAMPTZ,
    resource_url    TEXT,
    subject_id      TEXT,
    scopes          JSONB       NOT NULL DEFAULT '[]'::jsonb
                                CHECK (jsonb_typeof(scopes) = 'array'),
    meta            JSONB       NOT NULL DEFAULT '{}'::jsonb
                                CHECK (jsonb_typeof(meta) = 'object'),
    status          TEXT        NOT NULL DEFAULT 'connected',
    status_version  INTEGER     NOT NULL DEFAULT 0,
    last_error      TEXT,
    last_refresh_at TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX idx_oauth_creds_expires
    ON provider_oauth_credentials (expires_at)
    WHERE expires_at IS NOT NULL;

CREATE INDEX idx_oauth_creds_status
    ON provider_oauth_credentials (status);

CREATE TABLE provider_models (
    provider_id                 TEXT        NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    model_id                    TEXT        NOT NULL,
    source_kind                 TEXT        NOT NULL CHECK (source_kind IN ('discovered', 'manual')),
    metadata_source_provider_id TEXT,
    presence                    TEXT        NOT NULL CHECK (presence IN ('present', 'missing')),
    lifecycle_status            TEXT        CHECK (lifecycle_status IS NULL OR lifecycle_status IN ('alpha', 'beta', 'deprecated')),
    selection_policy            TEXT        NOT NULL DEFAULT 'auto'
                                            CHECK (selection_policy IN ('auto', 'force_enabled', 'force_disabled')),
    name                        TEXT,
    family                      TEXT,
    open_weights                BOOLEAN,
    limit_context               BIGINT      CHECK (limit_context IS NULL OR limit_context >= 0),
    cost_input                  NUMERIC     CHECK (cost_input IS NULL OR cost_input >= 0),
    cost_output                 NUMERIC     CHECK (cost_output IS NULL OR cost_output >= 0),
    cost_cache_read             NUMERIC     CHECK (cost_cache_read IS NULL OR cost_cache_read >= 0),
    cost_cache_write            NUMERIC     CHECK (cost_cache_write IS NULL OR cost_cache_write >= 0),
    metadata_json               JSONB       NOT NULL CHECK (jsonb_typeof(metadata_json) = 'object'),
    source_metadata_json        JSONB       CHECK (source_metadata_json IS NULL OR jsonb_typeof(source_metadata_json) = 'object'),
    snapshot_state              JSONB       NOT NULL DEFAULT '{"type":"edited","source":null}'::jsonb
                                            CHECK (
                                                jsonb_typeof(snapshot_state) = 'object'
                                                AND CASE snapshot_state ->> 'type'
                                                    WHEN 'unregistered' THEN NOT (snapshot_state ? 'source')
                                                    WHEN 'imported' THEN COALESCE(
                                                        jsonb_typeof(snapshot_state -> 'source') = 'object'
                                                        AND CASE (snapshot_state -> 'source') ->> 'type'
                                                            WHEN 'provider_catalog' THEN jsonb_typeof((snapshot_state -> 'source') -> 'provider_id') = 'string'
                                                            WHEN 'canonical'        THEN jsonb_typeof((snapshot_state -> 'source') -> 'model_id') = 'string'
                                                            WHEN 'discovery'        THEN TRUE
                                                            ELSE FALSE
                                                        END,
                                                        FALSE
                                                    )
                                                    WHEN 'edited' THEN
                                                        COALESCE((snapshot_state -> 'source') = 'null'::jsonb, FALSE)
                                                        OR COALESCE(
                                                            jsonb_typeof(snapshot_state -> 'source') = 'object'
                                                            AND CASE (snapshot_state -> 'source') ->> 'type'
                                                                WHEN 'provider_catalog' THEN jsonb_typeof((snapshot_state -> 'source') -> 'provider_id') = 'string'
                                                                WHEN 'canonical'        THEN jsonb_typeof((snapshot_state -> 'source') -> 'model_id') = 'string'
                                                                WHEN 'discovery'        THEN TRUE
                                                                ELSE FALSE
                                                            END,
                                                            FALSE
                                                        )
                                                    ELSE FALSE
                                                END
                                            ),
    revision                    BIGINT      NOT NULL DEFAULT 1 CHECK (revision > 0),
    created_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (provider_id, model_id)
) WITH (
    fillfactor = 85,
    toast_tuple_target = 128
);

CREATE INDEX idx_provider_models_provider_name
    ON provider_models (provider_id, name);

-- [PG 18] B-tree Skip Scan serves narrower filters on (presence, selection_policy)
-- without adding extra secondary indexes.
CREATE INDEX idx_provider_models_provider_state
    ON provider_models (provider_id, presence, lifecycle_status, selection_policy);

CREATE TABLE provider_model_cost_rules (
    provider_id         TEXT    NOT NULL,
    model_id            TEXT    NOT NULL,
    rule_index          INTEGER NOT NULL CHECK (rule_index >= 0),
    rule_kind           TEXT    NOT NULL CHECK (rule_kind IN ('context_over_200k', 'tier')),
    threshold_tokens    BIGINT  NOT NULL CHECK (threshold_tokens >= 0),
    cost_input          NUMERIC CHECK (cost_input IS NULL OR cost_input >= 0),
    cost_output         NUMERIC CHECK (cost_output IS NULL OR cost_output >= 0),
    cost_cache_read     NUMERIC CHECK (cost_cache_read IS NULL OR cost_cache_read >= 0),
    cost_cache_write    NUMERIC CHECK (cost_cache_write IS NULL OR cost_cache_write >= 0),
    PRIMARY KEY (provider_id, model_id, rule_index),
    UNIQUE (provider_id, model_id, rule_kind, threshold_tokens),
    FOREIGN KEY (provider_id, model_id) REFERENCES provider_models(provider_id, model_id) ON DELETE CASCADE
);

-- NOTE: `last_check` stores serialized `ProviderModelSyncSummary` JSON object
-- (verified at `storage/postgres/provider_models.rs:689`), NOT a timestamp.
CREATE TABLE provider_model_sync_state (
    provider_id         TEXT    PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    automatic_sync      BOOLEAN NOT NULL DEFAULT TRUE,
    has_successful_sync BOOLEAN NOT NULL DEFAULT FALSE,
    last_check          JSONB   CHECK (last_check IS NULL OR jsonb_typeof(last_check) = 'object')
);

-- Intentionally has NO FK to `providers` so historical cost plans survive
-- provider deletion for audit & retrospective cost computation.
-- [PG 18 + btree_gist] Temporal `UNIQUE (provider_id, effective_range WITHOUT OVERLAPS)`
-- rejects overlapping windows per provider (SQLSTATE 23P01) while allowing adjacent
-- half-open intervals `[t1, t2)` & `[t2, t3)` and open-ended current plans `[t3, )`.
CREATE TABLE provider_cost_plans (
    id                  TEXT        PRIMARY KEY,
    provider_id         TEXT        NOT NULL,
    effective_from      TIMESTAMPTZ NOT NULL,
    effective_to        TIMESTAMPTZ,
    effective_range     TSTZRANGE   NOT NULL GENERATED ALWAYS AS (
        tstzrange(effective_from, effective_to, '[)')
    ) STORED,
    basis               TEXT        NOT NULL,
    period              TEXT,
    price_usd_nanos     BIGINT,
    price_custom_nanos  BIGINT,
    price_currency      TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (effective_to IS NULL OR effective_to > effective_from),
    CONSTRAINT uq_provider_cost_plans_window
        UNIQUE (provider_id, effective_range WITHOUT OVERLAPS)
);

CREATE INDEX idx_provider_cost_plans_effective
    ON provider_cost_plans (provider_id, effective_from);

CREATE TABLE provider_account_holds (
    provider_id                     TEXT        PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    held                            BOOLEAN     NOT NULL,
    reason                          TEXT        CHECK (reason IS NULL OR reason IN ('verification_required', 'appeal_required', 'account_suspended')),
    source_operation                TEXT,
    account_label                   TEXT,
    action_url                      TEXT,
    learn_more_url                  TEXT,
    held_at                         TIMESTAMPTZ,
    updated_at                      TIMESTAMPTZ NOT NULL DEFAULT now(),
    evidence_revision               BIGINT      NOT NULL DEFAULT 0,
    evidence_oauth_connection_id    TEXT,
    evidence_at                     TIMESTAMPTZ,
    cleared_at                      TIMESTAMPTZ,
    CHECK (NOT held OR reason IS NOT NULL)
);

-- Monthly RANGE-partitioned time-series table (`stravia-db::partitions`).
CREATE TABLE provider_allowance_samples (
    -- [PG 18] Native UUIDv7 default for new samples; TEXT preserves legacy IDs losslessly.
    id              TEXT                NOT NULL DEFAULT uuidv7()::text,
    provider_id     TEXT                NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    allowance_key   TEXT                NOT NULL,
    sampled_at      TIMESTAMPTZ         NOT NULL,
    used_value      DOUBLE PRECISION,
    remaining_value DOUBLE PRECISION,
    limit_value     DOUBLE PRECISION,
    used_percent    DOUBLE PRECISION,
    amount_unit     TEXT,
    currency        TEXT,
    reset_at        TIMESTAMPTZ,
    PRIMARY KEY (sampled_at, id)
) PARTITION BY RANGE (sampled_at);

CREATE INDEX idx_provider_allowance_samples_item_time
    ON provider_allowance_samples (provider_id, allowance_key, sampled_at);

-- Unified suspension table merging legacy `provider_allowance_suspensions`
-- (`model_id IS NULL`) and `provider_model_allowance_suspensions` (`model_id IS NOT NULL`).
-- [PG 18 + btree_gist] Uses `UNIQUE NULLS NOT DISTINCT (provider_id, model_id,
-- effective_range WITHOUT OVERLAPS)` together with standard `MATCH SIMPLE` composite FK:
--   * Provider-wide cleared watermark rows (`model_id IS NULL AND NOT suspended`):
--     `effective_range IS NULL` (at most 1 watermark row per provider via NULLS NOT DISTINCT).
--   * Active / historical suspension windows (`suspended = TRUE`): canonical half-open
--     `effective_range` (`[start, end)` or open-ended `[start, )` for provider-wide);
--     overlapping windows are rejected (23P01) while adjacent `[t1, t2)` & `[t2, t3)` succeed.
--   * Model-scoped rows (`model_id IS NOT NULL`): `provider_models` FK cascades on delete
--     and `upper(effective_range) = until_at`.
CREATE TABLE provider_allowance_suspensions (
    id                      BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    provider_id             TEXT        NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    model_id                TEXT,
    suspended               BOOLEAN     NOT NULL DEFAULT TRUE,
    suspended_at            TIMESTAMPTZ,
    triggered_keys          TEXT[]      NOT NULL DEFAULT '{}',
    earliest_reset_at       TIMESTAMPTZ,
    until_at                TIMESTAMPTZ,
    evidence_at             TIMESTAMPTZ NOT NULL,
    effective_range         TSTZRANGE,
    CONSTRAINT uq_provider_allowance_suspensions_window
        UNIQUE NULLS NOT DISTINCT (provider_id, model_id, effective_range WITHOUT OVERLAPS),
    FOREIGN KEY (provider_id, model_id) REFERENCES provider_models(provider_id, model_id) ON DELETE CASCADE,
    CHECK (
        effective_range IS NULL
        OR (
            NOT isempty(effective_range)
            AND lower_inc(effective_range)
            AND NOT upper_inc(effective_range)
            AND lower(effective_range) IS NOT NULL
        )
    ),
    CHECK (
        (
            model_id IS NULL
            AND until_at IS NULL
            AND (
                (NOT suspended AND effective_range IS NULL)
                OR (suspended AND effective_range IS NOT NULL)
            )
        )
        OR (
            model_id IS NOT NULL
            AND suspended = TRUE
            AND until_at IS NOT NULL
            AND effective_range IS NOT NULL
            AND upper(effective_range) = until_at
        )
    )
);

-- Absorbs legacy 2-column patch table `worker_text_route_spaces` (`embedding_space_id`).
CREATE TABLE models (
    id                      TEXT        PRIMARY KEY,
    model_id                TEXT        NOT NULL UNIQUE,
    balance                 TEXT        NOT NULL DEFAULT 'traffic_equalization'
                                        CHECK (balance IN ('traffic_equalization', 'latency_preference')),
    is_enabled              BOOLEAN     NOT NULL DEFAULT TRUE,
    priority                INTEGER     NOT NULL DEFAULT 0,
    display_name            TEXT,
    default_thinking_level  TEXT        CHECK (default_thinking_level IS NULL OR default_thinking_level IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max')),
    billing_json            JSONB       CHECK (billing_json IS NULL OR jsonb_typeof(billing_json) = 'object'),
    purpose                 TEXT        CHECK (purpose IS NULL OR purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')),
    embedding_space_id      TEXT        CHECK (embedding_space_id IS NULL OR length(btrim(embedding_space_id)) > 0),
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (embedding_space_id IS NULL OR purpose IN ('embedding', 'rerank'))
);

-- Identity/Access join tables referencing `models`:
CREATE TABLE project_models (
    project_id  TEXT    NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    model_id    TEXT    NOT NULL REFERENCES models(id)   ON DELETE CASCADE,
    PRIMARY KEY (project_id, model_id)
);

CREATE TABLE agent_definition_configs (
    definition_id   TEXT        PRIMARY KEY,
    enabled         BOOLEAN     NOT NULL DEFAULT FALSE,
    model_id        TEXT        REFERENCES models(id) ON DELETE SET NULL,
    thinking_level  TEXT        CHECK (thinking_level IS NULL OR thinking_level IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max')),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Workers root entity (referenced by `model_backends` and all `worker_*` tables).
CREATE TABLE workers (
    id                  TEXT        PRIMARY KEY CHECK (length(btrim(id)) > 0),
    deployment_mode     TEXT        NOT NULL CHECK (deployment_mode IN ('managed_sidecar', 'remote')),
    name                TEXT        NOT NULL CHECK (length(btrim(name)) > 0),
    notes               TEXT        NOT NULL DEFAULT '',
    tags                JSONB       NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(tags) = 'array'),
    admin_state         TEXT        NOT NULL CHECK (admin_state IN ('pending', 'active', 'draining', 'disabled', 'revoked')),
    node_policy         JSONB       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(node_policy) = 'object'),
    cost_config_json    JSONB       CHECK (cost_config_json IS NULL OR jsonb_typeof(cost_config_json) = 'object'),
    hardware_snapshot   JSONB       CHECK (hardware_snapshot IS NULL OR jsonb_typeof(hardware_snapshot) = 'object'),
    runtime_snapshot    JSONB       CHECK (runtime_snapshot IS NULL OR jsonb_typeof(runtime_snapshot) = 'object'),
    last_seen_at        TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
) WITH (
    fillfactor = 85,
    toast_tuple_target = 128
);

CREATE INDEX idx_workers_admin_state
    ON workers (admin_state);

CREATE UNIQUE INDEX idx_workers_singleton_sidecar
    ON workers (deployment_mode)
    WHERE deployment_mode = 'managed_sidecar';

CREATE TABLE model_backends (
    id                      TEXT        PRIMARY KEY,
    model_id                TEXT        NOT NULL REFERENCES models(id)    ON DELETE CASCADE,
    backend_kind            TEXT        NOT NULL DEFAULT 'provider'
                                        CHECK (backend_kind IN ('provider', 'worker')),
    provider_id             TEXT        REFERENCES providers(id) ON DELETE RESTRICT,
    worker_id               TEXT        REFERENCES workers(id)   ON DELETE RESTRICT,
    worker_engine_id        TEXT,
    model                   TEXT        NOT NULL CHECK (btrim(model) <> ''),
    priority                INTEGER     NOT NULL DEFAULT 0,
    thinking_level_map      JSONB       NOT NULL DEFAULT '[{"level":"off","source":"generated","control":{"type":"hidden"}},{"level":"minimal","source":"generated","control":{"type":"hidden"}},{"level":"low","source":"generated","control":{"type":"hidden"}},{"level":"medium","source":"generated","control":{"type":"hidden"}},{"level":"high","source":"generated","control":{"type":"hidden"}},{"level":"xhigh","source":"generated","control":{"type":"hidden"}},{"level":"max","source":"generated","control":{"type":"hidden"}}]'::jsonb
                                        CHECK (jsonb_typeof(thinking_level_map) = 'array'),
    first_token_timeout_ms  BIGINT      NOT NULL DEFAULT 120000 CHECK (first_token_timeout_ms >= 0),
    target_retry_budget     INTEGER     NOT NULL DEFAULT 5      CHECK (target_retry_budget >= 0),
    target_cooldown_ms      BIGINT      NOT NULL DEFAULT 120000 CHECK (target_cooldown_ms >= 0),
    enabled                 BOOLEAN     NOT NULL DEFAULT TRUE,
    config_mode             TEXT        NOT NULL DEFAULT 'shared'
                                        CHECK (config_mode IN ('shared', 'custom')),
    max_queue_wait_ms       BIGINT      CHECK (max_queue_wait_ms IS NULL OR max_queue_wait_ms >= 0),
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (
        (backend_kind = 'provider' AND provider_id IS NOT NULL AND worker_id IS NULL AND worker_engine_id IS NULL)
        OR (backend_kind = 'worker' AND provider_id IS NULL AND worker_id IS NOT NULL AND length(btrim(worker_id)) > 0 AND worker_engine_id IS NOT NULL AND length(btrim(worker_engine_id)) > 0)
    )
);

CREATE INDEX idx_model_backends_model_id
    ON model_backends (model_id);

CREATE INDEX idx_model_backends_worker
    ON model_backends (worker_id, worker_engine_id, model)
    WHERE worker_id IS NOT NULL;

-- Absorbs legacy keyless search table `model_change_items` via `change_types`
-- (`TEXT[]` GIN) and `search_text` (`pg_trgm` GIN trigram acceleration).
CREATE TABLE model_changes (
    -- [PG 18] Native UUIDv7 default for new records; TEXT preserves legacy IDs.
    id              TEXT        PRIMARY KEY DEFAULT uuidv7()::text,
    provider_id     TEXT        NOT NULL,
    checked_at      TIMESTAMPTZ NOT NULL,
    source          TEXT        NOT NULL,
    change_types    TEXT[]      NOT NULL DEFAULT '{}',
    search_text     TEXT        NOT NULL DEFAULT '',
    record_json     JSONB       NOT NULL CHECK (jsonb_typeof(record_json) = 'object')
);

CREATE INDEX idx_model_changes_order
    ON model_changes (checked_at DESC, id DESC);

CREATE INDEX idx_model_changes_provider_order
    ON model_changes (provider_id, checked_at DESC, id DESC);

CREATE INDEX idx_model_changes_change_types
    ON model_changes USING GIN (change_types);

CREATE INDEX idx_model_changes_search_trgm
    ON model_changes USING GIN (search_text gin_trgm_ops);

CREATE TABLE web_providers (
    id                  TEXT        PRIMARY KEY,
    name                TEXT        NOT NULL,
    kind                TEXT        NOT NULL CHECK (length(btrim(kind)) > 0),
    api_key             TEXT        CHECK (api_key IS NULL OR length(btrim(api_key)) > 0),
    last_test_success   BOOLEAN,
    last_test_at        TIMESTAMPTZ,
    config_json         JSONB       CHECK (config_json IS NULL OR jsonb_typeof(config_json) = 'object'),
    proxy_mode          TEXT        NOT NULL DEFAULT 'system' CHECK (length(btrim(proxy_mode)) > 0),
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Eliminates legacy `LOCK TABLE web_providers IN SHARE ROW EXCLUSIVE MODE`
-- at `storage/postgres/web_providers.rs:54,98`.
CREATE UNIQUE INDEX idx_web_providers_name_lower
    ON web_providers (lower(btrim(name)));

CREATE TABLE worker_credentials (
    key_id          TEXT        PRIMARY KEY CHECK (length(btrim(key_id)) > 0),
    worker_id       TEXT        NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    secret_hash     TEXT        NOT NULL CHECK (length(btrim(secret_hash)) > 0),
    status          TEXT        NOT NULL CHECK (status IN ('active', 'retiring', 'revoked')),
    expires_at      TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at    TIMESTAMPTZ,
    CHECK (status <> 'retiring' OR expires_at IS NOT NULL)
);

CREATE UNIQUE INDEX idx_worker_credentials_active_worker
    ON worker_credentials (worker_id)
    WHERE status = 'active';

CREATE INDEX idx_worker_credentials_retiring_expires
    ON worker_credentials (expires_at)
    WHERE status = 'retiring';

CREATE INDEX idx_worker_credentials_worker_status
    ON worker_credentials (worker_id, status);

CREATE TABLE worker_enrollment_tokens (
    token_hash  TEXT        PRIMARY KEY CHECK (length(btrim(token_hash)) > 0),
    worker_id   TEXT        NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    expires_at  TIMESTAMPTZ NOT NULL,
    consumed_at TIMESTAMPTZ,
    revoked_at  TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (consumed_at IS NULL OR revoked_at IS NULL)
);

CREATE INDEX idx_worker_enrollment_tokens_expires
    ON worker_enrollment_tokens (expires_at);

CREATE INDEX idx_worker_enrollment_tokens_worker
    ON worker_enrollment_tokens (worker_id);

CREATE TABLE worker_models (
    worker_id           TEXT        NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    engine_id           TEXT        NOT NULL CHECK (length(btrim(engine_id)) > 0),
    model_id            TEXT        NOT NULL CHECK (length(btrim(model_id)) > 0),
    install_state       TEXT        NOT NULL CHECK (install_state IN ('ready', 'unavailable')),
    capabilities_json   JSONB       NOT NULL CHECK (jsonb_typeof(capabilities_json) = 'object'),
    source_meta_json    JSONB       NOT NULL CHECK (jsonb_typeof(source_meta_json) = 'object'),
    disk_bytes          BIGINT      NOT NULL DEFAULT 0 CHECK (disk_bytes >= 0),
    last_reported_at    TIMESTAMPTZ NOT NULL,
    selection_policy    TEXT        NOT NULL DEFAULT 'auto' CHECK (selection_policy IN ('auto', 'force_disabled')),
    display_name        TEXT        CHECK (display_name IS NULL OR length(btrim(display_name)) > 0),
    defaults_json       JSONB       NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(defaults_json) = 'object'),
    cost_config_json    JSONB       CHECK (cost_config_json IS NULL OR jsonb_typeof(cost_config_json) = 'object'),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (worker_id, engine_id, model_id)
);

CREATE INDEX idx_worker_models_engine_state
    ON worker_models (engine_id, install_state);

CREATE TABLE worker_model_download_jobs (
    id                  TEXT        PRIMARY KEY CHECK (length(btrim(id)) > 0),
    worker_id           TEXT        NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    engine_id           TEXT        NOT NULL CHECK (length(btrim(engine_id)) > 0),
    worker_model_id     TEXT        NOT NULL CHECK (length(btrim(worker_model_id)) > 0),
    status              TEXT        NOT NULL CHECK (status IN ('queued', 'running', 'paused', 'completed', 'failed', 'cancelled')),
    stage               TEXT        CHECK (stage IS NULL OR stage IN ('preflight', 'probing_mirrors', 'downloading', 'verifying', 'committing')),
    request_spec_json   JSONB       NOT NULL CHECK (jsonb_typeof(request_spec_json) = 'object'),
    total_bytes         BIGINT      NOT NULL DEFAULT 0 CHECK (total_bytes >= 0),
    downloaded_bytes    BIGINT      NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0),
    -- [PG 18] Virtual generated column (zero disk/WAL overhead; not indexed).
    progress_permille   INTEGER     GENERATED ALWAYS AS (
                                        CASE
                                            WHEN total_bytes > 0 THEN LEAST(1000, ((downloaded_bytes * 1000) / total_bytes)::integer)
                                            ELSE 0
                                        END
                                    ) VIRTUAL,
    selected_mirror     TEXT        CHECK (selected_mirror IS NULL OR length(btrim(selected_mirror)) > 0),
    retry_count         INTEGER     NOT NULL DEFAULT 0 CHECK (retry_count >= 0),
    error_code          TEXT        CHECK (error_code IS NULL OR length(btrim(error_code)) > 0),
    error_message       TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at         TIMESTAMPTZ
);

CREATE UNIQUE INDEX idx_worker_download_jobs_active_model
    ON worker_model_download_jobs (worker_id, engine_id, worker_model_id)
    WHERE status IN ('queued', 'running', 'paused');

CREATE INDEX idx_worker_download_jobs_finished
    ON worker_model_download_jobs (finished_at)
    WHERE finished_at IS NOT NULL;

CREATE INDEX idx_worker_download_jobs_worker_queue
    ON worker_model_download_jobs (worker_id, status, created_at);

CREATE TABLE worker_model_license_acceptances (
    model_source_key    TEXT        NOT NULL CHECK (length(btrim(model_source_key)) > 0),
    license_id          TEXT        NOT NULL CHECK (length(btrim(license_id)) > 0),
    accepted_by         TEXT        NOT NULL CHECK (length(btrim(accepted_by)) > 0),
    accepted_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (model_source_key, license_id)
);

CREATE TABLE worker_engine_spec_caches (
    engine_id       TEXT        NOT NULL CHECK (length(btrim(engine_id)) > 0),
    engine_tag      TEXT        NOT NULL CHECK (length(btrim(engine_tag)) > 0),
    specs_json      JSONB       NOT NULL CHECK (jsonb_typeof(specs_json) IN ('object', 'array')),
    licenses_json   JSONB       NOT NULL CHECK (jsonb_typeof(licenses_json) IN ('object', 'array')),
    etag            TEXT        CHECK (etag IS NULL OR length(btrim(etag)) > 0),
    source_kind     TEXT        NOT NULL CHECK (source_kind IN ('github_upstream', 'stravia_updater', 'local_import')),
    fetched_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (engine_id, engine_tag)
);

-- Multi-replica Worker WebSocket routing table (replaces single-process
-- `InMemoryWorkerConnectionRegistry` discovery gap). Auto-cascades on dead
-- replica lease cleanup.
CREATE TABLE worker_replica_routes (
    worker_id       TEXT        PRIMARY KEY REFERENCES workers(id) ON DELETE CASCADE,
    replica_id      TEXT        NOT NULL REFERENCES replica_leases(replica_id) ON DELETE CASCADE,
    internal_addr   TEXT        NOT NULL CHECK (length(btrim(internal_addr)) > 0),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX idx_worker_replica_routes_replica
    ON worker_replica_routes (replica_id);

-- Monthly RANGE-partitioned worker telemetry tables (`stravia-db::partitions`).
CREATE TABLE worker_telemetry_buckets (
    worker_id                       TEXT                NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    bucket_start                    TIMESTAMPTZ         NOT NULL
                                                        CHECK (date_trunc('minute', bucket_start AT TIME ZONE 'UTC') = (bucket_start AT TIME ZONE 'UTC')),
    sample_count                    BIGINT              NOT NULL CHECK (sample_count > 0),
    vram_total_bytes                BIGINT              CHECK (vram_total_bytes IS NULL OR vram_total_bytes >= 0),
    vram_used_bytes_sum             BIGINT              CHECK (vram_used_bytes_sum IS NULL OR vram_used_bytes_sum >= 0),
    vram_used_bytes_max             BIGINT              CHECK (vram_used_bytes_max IS NULL OR vram_used_bytes_max >= 0),
    vram_sample_count               BIGINT              NOT NULL DEFAULT 0 CHECK (vram_sample_count >= 0),
    gpu_utilization_percent_sum     DOUBLE PRECISION    CHECK (gpu_utilization_percent_sum IS NULL OR gpu_utilization_percent_sum >= 0),
    gpu_utilization_percent_max     DOUBLE PRECISION    CHECK (gpu_utilization_percent_max IS NULL OR (gpu_utilization_percent_max >= 0 AND gpu_utilization_percent_max <= 100)),
    gpu_utilization_sample_count    BIGINT              NOT NULL DEFAULT 0 CHECK (gpu_utilization_sample_count >= 0),
    gpu_temperature_celsius_sum     DOUBLE PRECISION,
    gpu_temperature_celsius_max     DOUBLE PRECISION,
    gpu_temperature_sample_count    BIGINT              NOT NULL DEFAULT 0 CHECK (gpu_temperature_sample_count >= 0),
    ram_total_bytes                 BIGINT              CHECK (ram_total_bytes IS NULL OR ram_total_bytes >= 0),
    ram_used_bytes_sum              BIGINT              CHECK (ram_used_bytes_sum IS NULL OR ram_used_bytes_sum >= 0),
    ram_used_bytes_max              BIGINT              CHECK (ram_used_bytes_max IS NULL OR ram_used_bytes_max >= 0),
    ram_sample_count                BIGINT              NOT NULL DEFAULT 0 CHECK (ram_sample_count >= 0),
    cpu_utilization_percent_sum     DOUBLE PRECISION    CHECK (cpu_utilization_percent_sum IS NULL OR cpu_utilization_percent_sum >= 0),
    cpu_utilization_percent_max     DOUBLE PRECISION    CHECK (cpu_utilization_percent_max IS NULL OR (cpu_utilization_percent_max >= 0 AND cpu_utilization_percent_max <= 100)),
    cpu_utilization_sample_count    BIGINT              NOT NULL DEFAULT 0 CHECK (cpu_utilization_sample_count >= 0),
    disk_total_bytes                BIGINT              CHECK (disk_total_bytes IS NULL OR disk_total_bytes >= 0),
    disk_available_bytes_min        BIGINT              CHECK (disk_available_bytes_min IS NULL OR disk_available_bytes_min >= 0),
    slots_total_max                 BIGINT              NOT NULL DEFAULT 0 CHECK (slots_total_max >= 0),
    slots_used_sum                  BIGINT              NOT NULL DEFAULT 0 CHECK (slots_used_sum >= 0),
    slots_used_max                  BIGINT              NOT NULL DEFAULT 0 CHECK (slots_used_max >= 0),
    active_tasks_sum                BIGINT              NOT NULL DEFAULT 0 CHECK (active_tasks_sum >= 0),
    active_tasks_max                BIGINT              NOT NULL DEFAULT 0 CHECK (active_tasks_max >= 0),
    queued_tasks_sum                BIGINT              NOT NULL DEFAULT 0 CHECK (queued_tasks_sum >= 0),
    queued_tasks_max                BIGINT              NOT NULL DEFAULT 0 CHECK (queued_tasks_max >= 0),
    active_downloads_max            BIGINT              NOT NULL DEFAULT 0 CHECK (active_downloads_max >= 0),
    updated_at                      TIMESTAMPTZ         NOT NULL DEFAULT now(),
    PRIMARY KEY (worker_id, bucket_start),
    CHECK ((vram_sample_count = 0 AND vram_used_bytes_sum IS NULL AND vram_used_bytes_max IS NULL)
        OR (vram_sample_count > 0 AND vram_used_bytes_sum IS NOT NULL AND vram_used_bytes_max IS NOT NULL)),
    CHECK ((gpu_utilization_sample_count = 0 AND gpu_utilization_percent_sum IS NULL AND gpu_utilization_percent_max IS NULL)
        OR (gpu_utilization_sample_count > 0 AND gpu_utilization_percent_sum IS NOT NULL AND gpu_utilization_percent_max IS NOT NULL)),
    CHECK ((gpu_temperature_sample_count = 0 AND gpu_temperature_celsius_sum IS NULL AND gpu_temperature_celsius_max IS NULL)
        OR (gpu_temperature_sample_count > 0 AND gpu_temperature_celsius_sum IS NOT NULL AND gpu_temperature_celsius_max IS NOT NULL)),
    CHECK ((ram_sample_count = 0 AND ram_used_bytes_sum IS NULL AND ram_used_bytes_max IS NULL)
        OR (ram_sample_count > 0 AND ram_used_bytes_sum IS NOT NULL AND ram_used_bytes_max IS NOT NULL)),
    CHECK ((cpu_utilization_sample_count = 0 AND cpu_utilization_percent_sum IS NULL AND cpu_utilization_percent_max IS NULL)
        OR (cpu_utilization_sample_count > 0 AND cpu_utilization_percent_sum IS NOT NULL AND cpu_utilization_percent_max IS NOT NULL))
) PARTITION BY RANGE (bucket_start);

CREATE INDEX idx_worker_telemetry_buckets_bucket_start
    ON worker_telemetry_buckets (bucket_start);

CREATE TABLE worker_telemetry_gpu_buckets (
    worker_id                       TEXT                NOT NULL,
    bucket_start                    TIMESTAMPTZ         NOT NULL
                                                        CHECK (date_trunc('minute', bucket_start AT TIME ZONE 'UTC') = (bucket_start AT TIME ZONE 'UTC')),
    device_id                       TEXT                NOT NULL CHECK (length(btrim(device_id)) > 0),
    vram_total_bytes                BIGINT              CHECK (vram_total_bytes IS NULL OR vram_total_bytes >= 0),
    vram_used_bytes_sum             BIGINT              CHECK (vram_used_bytes_sum IS NULL OR vram_used_bytes_sum >= 0),
    vram_used_bytes_max             BIGINT              CHECK (vram_used_bytes_max IS NULL OR vram_used_bytes_max >= 0),
    vram_sample_count               BIGINT              NOT NULL DEFAULT 0 CHECK (vram_sample_count >= 0),
    gpu_utilization_percent_sum     DOUBLE PRECISION    CHECK (gpu_utilization_percent_sum IS NULL OR gpu_utilization_percent_sum >= 0),
    gpu_utilization_percent_max     DOUBLE PRECISION    CHECK (gpu_utilization_percent_max IS NULL OR (gpu_utilization_percent_max >= 0 AND gpu_utilization_percent_max <= 100)),
    gpu_utilization_sample_count    BIGINT              NOT NULL DEFAULT 0 CHECK (gpu_utilization_sample_count >= 0),
    gpu_temperature_celsius_sum     DOUBLE PRECISION,
    gpu_temperature_celsius_max     DOUBLE PRECISION,
    gpu_temperature_sample_count    BIGINT              NOT NULL DEFAULT 0 CHECK (gpu_temperature_sample_count >= 0),
    updated_at                      TIMESTAMPTZ         NOT NULL DEFAULT now(),
    PRIMARY KEY (worker_id, bucket_start, device_id),
    FOREIGN KEY (worker_id, bucket_start) REFERENCES worker_telemetry_buckets(worker_id, bucket_start) ON DELETE CASCADE,
    CHECK ((vram_sample_count = 0 AND vram_used_bytes_sum IS NULL AND vram_used_bytes_max IS NULL)
        OR (vram_sample_count > 0 AND vram_used_bytes_sum IS NOT NULL AND vram_used_bytes_max IS NOT NULL)),
    CHECK ((gpu_utilization_sample_count = 0 AND gpu_utilization_percent_sum IS NULL AND gpu_utilization_percent_max IS NULL)
        OR (gpu_utilization_sample_count > 0 AND gpu_utilization_percent_sum IS NOT NULL AND gpu_utilization_percent_max IS NOT NULL)),
    CHECK ((gpu_temperature_sample_count = 0 AND gpu_temperature_celsius_sum IS NULL AND gpu_temperature_celsius_max IS NULL)
        OR (gpu_temperature_sample_count > 0 AND gpu_temperature_celsius_sum IS NOT NULL AND gpu_temperature_celsius_max IS NOT NULL))
) PARTITION BY RANGE (bucket_start);


-- ============================================================================
-- SECTION 4: SHARED CONTENT CAS + VENDOR PLUGINS & ATOMIC JOURNAL
-- (2 shared content tables + 14 vendor plugin/atomic tables + 1 sequence)
-- ============================================================================

CREATE TABLE content_scopes (
    id          BIGINT  GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    principal   TEXT    NOT NULL UNIQUE
);

-- Shared deduplicated content store (absorbs `content_gc` via `gc_candidate_at`).
-- Supports inline zstd payload (`storage_kind = 0`) or future external object
-- offload (`storage_kind = 1`). `SET STORAGE EXTERNAL` prevents PG PGLZ from
-- re-compressing already zstd-compressed bytes.
CREATE TABLE contents (
    id              BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    scope_id        BIGINT      NOT NULL REFERENCES content_scopes(id) ON DELETE RESTRICT,
    digest          BYTEA       NOT NULL CHECK (octet_length(digest) = 32),
    format          SMALLINT    NOT NULL CHECK (format IN (0, 1)),
    raw_len         BIGINT      NOT NULL CHECK (raw_len >= 0),
    storage_kind    SMALLINT    NOT NULL DEFAULT 0 CHECK (storage_kind IN (0, 1)),
    body            BYTEA,
    external_key    TEXT,
    gc_candidate_at TIMESTAMPTZ,
    UNIQUE (scope_id, digest),
    UNIQUE (scope_id, id),
    CHECK (
        (storage_kind = 0 AND body IS NOT NULL AND external_key IS NULL)
        OR (storage_kind = 1 AND body IS NULL AND external_key IS NOT NULL AND length(btrim(external_key)) > 0)
    )
);

ALTER TABLE contents ALTER COLUMN body SET STORAGE EXTERNAL;

CREATE INDEX idx_contents_gc_candidate
    ON contents (gc_candidate_at, id)
    WHERE gc_candidate_at IS NOT NULL;

-- Replaces 1-row table `vendor_plugin_check_sequence`.
CREATE SEQUENCE vendor_plugin_check_seq START WITH 1 INCREMENT BY 1;

CREATE TABLE vendor_plugins (
    vendor_id       TEXT        PRIMARY KEY,
    version         TEXT        NOT NULL,
    source          TEXT        NOT NULL CHECK (source IN ('builtin', 'local', 'marketplace')),
    descriptor      JSONB       NOT NULL CHECK (jsonb_typeof(descriptor) = 'object'),
    digest          TEXT        NOT NULL,
    revision        BIGINT      NOT NULL CHECK (revision > 0),
    data_epoch      BIGINT      NOT NULL CHECK (data_epoch >= 0),
    installed_at    TIMESTAMPTZ NOT NULL,
    origin          TEXT
);

CREATE TABLE vendor_plugin_sources (
    id                  TEXT    PRIMARY KEY,
    source_json         JSONB   NOT NULL CHECK (jsonb_typeof(source_json) = 'object'),
    repository_id       TEXT    NOT NULL UNIQUE,
    repository          TEXT    NOT NULL,
    fingerprint         TEXT    NOT NULL,
    trust_revision      BIGINT  NOT NULL,
    enabled             BOOLEAN NOT NULL,
    check_generation    BIGINT  NOT NULL DEFAULT 0,
    incomplete          BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE TABLE vendor_plugin_catalogs (
    source_id       TEXT    NOT NULL REFERENCES vendor_plugin_sources(id) ON DELETE CASCADE,
    release_id      TEXT    NOT NULL,
    catalog_json    JSONB   NOT NULL CHECK (jsonb_typeof(catalog_json) = 'object'),
    PRIMARY KEY (source_id, release_id)
);

CREATE TABLE vendor_plugin_seen_digests (
    source_id   TEXT    NOT NULL,
    vendor_id   TEXT    NOT NULL,
    version     TEXT    NOT NULL,
    digest      TEXT    NOT NULL,
    conflict    BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (source_id, vendor_id, version)
);

-- Storage audit note: `payload` stores uncompressed plaintext UTF-8 JSON bytes
-- (`serde_json::to_vec`, up to 256 KiB across all vendor plugins), NOT pre-compressed
-- or encrypted ciphertext; intentionally retains default `STORAGE EXTENDED` so PG TOAST
-- compresses it instead of wasting disk/IO.
CREATE TABLE vendor_private_state (
    provider_id     TEXT        PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    vendor_id       TEXT        NOT NULL,
    format_version  TEXT        NOT NULL,
    payload         BYTEA       NOT NULL CHECK (octet_length(payload) <= 262144),
    updated_at      TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_vendor_private_state_vendor
    ON vendor_private_state (vendor_id);

-- Per-lineage row-level lock anchor (`SELECT 1 ... FOR UPDATE`), eliminating
-- global advisory lock `7342179085017261` in `plugin/atomic_store.rs`.
CREATE TABLE vendor_atomic_lineages (
    principal           TEXT        NOT NULL,
    admission_id        TEXT        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL,
    history_epoch       BIGINT      NOT NULL DEFAULT 0,
    boundary_head       TEXT,
    model_turn_cursor   TEXT,
    branched            BOOLEAN     NOT NULL DEFAULT FALSE,
    PRIMARY KEY (principal, admission_id)
);

CREATE INDEX idx_vendor_atomic_lineages_created
    ON vendor_atomic_lineages (created_at);

-- Atomic `UPDATE ... RETURNING OLD.generation, NEW.generation` [PG 18] replaces
-- global advisory lock on provider fence bumps.
CREATE TABLE vendor_atomic_provider_fences (
    provider_id TEXT    PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    generation  BIGINT  NOT NULL
);

CREATE TABLE vendor_atomic_leases (
    principal       TEXT        NOT NULL,
    admission_id    TEXT        NOT NULL,
    lease_id        TEXT        NOT NULL,
    expires_at      TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (principal, admission_id, lease_id)
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

CREATE INDEX idx_vendor_atomic_leases_expires
    ON vendor_atomic_leases (expires_at);

CREATE TABLE vendor_atomic_cells (
    vendor_id       TEXT    NOT NULL,
    provider_id     TEXT    NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    principal       TEXT    NOT NULL,
    admission_id    TEXT    NOT NULL,
    cell_key        TEXT    NOT NULL,
    revision        BIGINT  NOT NULL,
    payload         BYTEA,
    journal_head    TEXT,
    PRIMARY KEY (vendor_id, provider_id, principal, admission_id, cell_key)
);

CREATE INDEX idx_vendor_atomic_cells_admission
    ON vendor_atomic_cells (principal, admission_id);

CREATE INDEX idx_vendor_atomic_cells_provider
    ON vendor_atomic_cells (provider_id);

CREATE TABLE vendor_atomic_checkpoints (
    principal           TEXT        NOT NULL,
    checkpoint_id       TEXT        NOT NULL,
    admission_id        TEXT        NOT NULL,
    lease_id            TEXT        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL,
    boundary_head       TEXT,
    model_turn_cursor   TEXT,
    fork_count          BIGINT      NOT NULL DEFAULT 0,
    PRIMARY KEY (principal, checkpoint_id)
);

CREATE INDEX idx_vendor_atomic_checkpoints_created
    ON vendor_atomic_checkpoints (created_at);

CREATE TABLE vendor_atomic_checkpoint_cells (
    principal       TEXT    NOT NULL,
    checkpoint_id   TEXT    NOT NULL,
    vendor_id       TEXT    NOT NULL,
    provider_id     TEXT    NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    cell_key        TEXT    NOT NULL,
    revision        BIGINT  NOT NULL,
    payload         BYTEA,
    journal_head    TEXT,
    PRIMARY KEY (principal, checkpoint_id, vendor_id, provider_id, cell_key),
    FOREIGN KEY (principal, checkpoint_id) REFERENCES vendor_atomic_checkpoints(principal, checkpoint_id) ON DELETE CASCADE
);

CREATE INDEX idx_vendor_atomic_checkpoint_cells_provider
    ON vendor_atomic_checkpoint_cells (provider_id, vendor_id);

CREATE TABLE vendor_atomic_journal_nodes (
    node_id         TEXT    PRIMARY KEY,
    principal       TEXT    NOT NULL,
    vendor_id       TEXT    NOT NULL,
    provider_id     TEXT    NOT NULL,
    data_epoch      BIGINT  NOT NULL,
    previous_id     TEXT,
    content_id      BIGINT  NOT NULL REFERENCES contents(id) ON DELETE RESTRICT,
    logical_size    BIGINT  NOT NULL CHECK (logical_size >= 0),
    document_size   BIGINT  NOT NULL CHECK (document_size >= 0)
);

CREATE INDEX idx_vendor_atomic_journal_nodes_content
    ON vendor_atomic_journal_nodes (content_id);

CREATE INDEX idx_vendor_atomic_journal_nodes_previous
    ON vendor_atomic_journal_nodes (previous_id)
    WHERE previous_id IS NOT NULL;

-- Legacy redundant prefix index `vendor_atomic_journal_pins_lease_idx`
-- `(principal, admission_id, lease_id)` dropped (strict prefix of PK).
CREATE TABLE vendor_atomic_journal_pins (
    principal       TEXT    NOT NULL,
    admission_id    TEXT    NOT NULL,
    lease_id        TEXT    NOT NULL,
    node_id         TEXT    NOT NULL REFERENCES vendor_atomic_journal_nodes(node_id) ON DELETE CASCADE,
    staged_bytes    BIGINT  NOT NULL DEFAULT 0 CHECK (staged_bytes >= 0),
    PRIMARY KEY (principal, admission_id, lease_id, node_id)
);

CREATE INDEX idx_vendor_atomic_journal_pins_node
    ON vendor_atomic_journal_pins (node_id);

CREATE TABLE vendor_atomic_boundary_facts (
    node_id             TEXT    PRIMARY KEY,
    principal           TEXT    NOT NULL,
    vendor_id           TEXT    NOT NULL,
    provider_id         TEXT    NOT NULL,
    provider_fence      BIGINT  NOT NULL,
    previous_id         TEXT,
    boundary_id         TEXT    NOT NULL,
    window_id           TEXT    NOT NULL,
    owner_admission_id  TEXT    NOT NULL,
    source_admission_id TEXT    NOT NULL,
    source_item_gap     BIGINT  NOT NULL,
    source_unit_gap     BIGINT  NOT NULL,
    prefix_hash         BYTEA   NOT NULL,
    controls_hash       BYTEA   NOT NULL
);

CREATE UNIQUE INDEX idx_vendor_atomic_boundary_facts_candidate
    ON vendor_atomic_boundary_facts (principal, vendor_id, provider_id, provider_fence, owner_admission_id, boundary_id);

CREATE INDEX idx_vendor_atomic_boundary_facts_previous
    ON vendor_atomic_boundary_facts (previous_id)
    WHERE previous_id IS NOT NULL;


-- ============================================================================
-- SECTION 5: EXECUTION STATE (TURN CHAIN, MARKERS, COMPACTION, ARTIFACTS,
--            REDACTION, WORKER TRANSFER GRANTS)
-- (21 tables here; `content_scopes` + `contents` in Section 4 = 23 total)
-- ============================================================================

-- Absorbs 4 1:1 SQLite-era split/GC tables:
--   * `turn_node_payloads`            -> `payload` (TOAST EXTERNAL, out-of-line)
--   * `turn_node_retention`           -> `deleting` (eliminates 15+ NOT EXISTS subqueries)
--   * `turn_node_gc`                  -> `gc_candidate_at` + partial index
--   * `turn_node_atomic_checkpoints`  -> `(atomic_checkpoint_principal, atomic_checkpoint_id)`
--                                        with MATCH SIMPLE FK ON DELETE SET NULL
CREATE TABLE turn_nodes (
    node_pk                     BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id                          TEXT        NOT NULL UNIQUE,
    scope_id                    BIGINT      NOT NULL REFERENCES content_scopes(id) ON DELETE RESTRICT,
    kind                        TEXT        NOT NULL CHECK (kind IN ('response', 'agent', 'web_search')),
    parent_pk                   BIGINT,
    payload_version             BIGINT      NOT NULL CHECK (payload_version > 0),
    payload                     BYTEA       NOT NULL,
    deleting                    BOOLEAN     NOT NULL DEFAULT FALSE,
    gc_candidate_at             TIMESTAMPTZ,
    created_at                  TIMESTAMPTZ NOT NULL,
    prefix_namespace            TEXT,
    prefix_fingerprint          TEXT,
    prefix_item_count           BIGINT,
    prefix_completed_at         TIMESTAMPTZ,
    prefix_projection_version   BIGINT,
    prefix_controls_fingerprint TEXT,
    prefix_context_fingerprint  TEXT,
    atomic_checkpoint_principal TEXT,
    atomic_checkpoint_id        TEXT,
    -- Required FK target keys for `turn_node_contents` and self-referential parent FK:
    UNIQUE (node_pk, scope_id),
    UNIQUE (node_pk, scope_id, kind),
    FOREIGN KEY (parent_pk, scope_id, kind)
        REFERENCES turn_nodes(node_pk, scope_id, kind) DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY (atomic_checkpoint_principal, atomic_checkpoint_id)
        REFERENCES vendor_atomic_checkpoints(principal, checkpoint_id) ON DELETE SET NULL,
    CHECK ((atomic_checkpoint_principal IS NULL) = (atomic_checkpoint_id IS NULL))
);

ALTER TABLE turn_nodes ALTER COLUMN payload SET STORAGE EXTERNAL;

CREATE INDEX idx_turn_nodes_created_at
    ON turn_nodes (created_at, node_pk);

CREATE INDEX idx_turn_nodes_parent
    ON turn_nodes (parent_pk, scope_id, kind)
    WHERE parent_pk IS NOT NULL;

CREATE INDEX idx_turn_nodes_scope
    ON turn_nodes (scope_id);

CREATE INDEX idx_turn_nodes_prefix
    ON turn_nodes (scope_id, kind, prefix_namespace, prefix_fingerprint, prefix_item_count DESC, prefix_completed_at DESC, id DESC)
    WHERE prefix_namespace IS NOT NULL AND NOT deleting;

CREATE INDEX idx_turn_nodes_prefix_projection
    ON turn_nodes (scope_id, kind, prefix_projection_version, prefix_controls_fingerprint, prefix_context_fingerprint, prefix_item_count DESC, prefix_completed_at DESC, id DESC)
    WHERE prefix_projection_version IS NOT NULL
      AND prefix_controls_fingerprint IS NOT NULL
      AND prefix_context_fingerprint IS NOT NULL
      AND NOT deleting;

CREATE INDEX idx_turn_nodes_gc_candidate
    ON turn_nodes (gc_candidate_at, node_pk)
    WHERE gc_candidate_at IS NOT NULL;

CREATE INDEX idx_turn_nodes_atomic_checkpoint
    ON turn_nodes (atomic_checkpoint_principal, atomic_checkpoint_id)
    WHERE atomic_checkpoint_id IS NOT NULL;

CREATE TABLE turn_node_contents (
    node_pk     BIGINT  NOT NULL,
    scope_id    BIGINT  NOT NULL,
    ordinal     BIGINT  NOT NULL CHECK (ordinal >= 0),
    content_id  BIGINT  NOT NULL,
    PRIMARY KEY (node_pk, ordinal),
    UNIQUE (node_pk, content_id),
    FOREIGN KEY (node_pk, scope_id)    REFERENCES turn_nodes(node_pk, scope_id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, content_id) REFERENCES contents(scope_id, id)        ON DELETE RESTRICT
);

CREATE INDEX idx_turn_node_contents_content
    ON turn_node_contents (content_id);

-- Absorbs legacy `history_marker_gc` via `gc_candidate_at`.
CREATE TABLE history_markers (
    reference           TEXT        PRIMARY KEY,
    principal           TEXT        NOT NULL,
    kind                TEXT        NOT NULL CHECK (kind IN ('platform', 'thinking')),
    activity            TEXT        NOT NULL,
    tool_id             TEXT,
    call_payload        JSONB,
    execution_state     TEXT        CHECK (execution_state IS NULL OR execution_state IN ('pending', 'running', 'completed', 'failed', 'interrupted')),
    execution_owner     TEXT,
    lease_expires_at    TIMESTAMPTZ,
    execution_deadline  TIMESTAMPTZ,
    published_at        TIMESTAMPTZ,
    pending_until       TIMESTAMPTZ,
    segment_payload     BYTEA,
    gc_candidate_at     TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL,
    updated_at          TIMESTAMPTZ NOT NULL,
    CHECK (
        (kind = 'thinking' AND tool_id IS NULL AND call_payload IS NULL AND execution_state IS NULL AND segment_payload IS NOT NULL)
        OR (kind = 'platform' AND tool_id IS NOT NULL AND call_payload IS NOT NULL AND execution_state IS NOT NULL AND execution_deadline IS NOT NULL)
    ),
    CHECK (published_at IS NULL OR pending_until IS NULL)
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

-- Pre-compressed via `stravia_observation::storage_codec` (zstd descriptor);
-- skip redundant PG TOAST compression.
ALTER TABLE history_markers ALTER COLUMN segment_payload SET STORAGE EXTERNAL;

CREATE INDEX idx_history_markers_principal_reference
    ON history_markers (principal, reference);

CREATE INDEX idx_history_markers_execution
    ON history_markers (execution_state, lease_expires_at, execution_deadline)
    WHERE execution_state IN ('pending', 'running');

CREATE INDEX idx_history_markers_pending_until
    ON history_markers (pending_until)
    WHERE pending_until IS NOT NULL;

CREATE INDEX idx_history_markers_published_at
    ON history_markers (published_at)
    WHERE published_at IS NOT NULL;

CREATE INDEX idx_history_markers_gc_candidate
    ON history_markers (gc_candidate_at, reference)
    WHERE gc_candidate_at IS NOT NULL;

CREATE TABLE history_marker_contents (
    reference   TEXT    NOT NULL REFERENCES history_markers(reference) ON DELETE CASCADE,
    ordinal     BIGINT  NOT NULL CHECK (ordinal >= 0),
    content_id  BIGINT  NOT NULL REFERENCES contents(id) ON DELETE RESTRICT,
    PRIMARY KEY (reference, ordinal),
    UNIQUE (reference, content_id)
);

CREATE INDEX idx_history_marker_contents_content
    ON history_marker_contents (content_id);

CREATE TABLE turn_node_markers (
    node_pk     BIGINT  NOT NULL REFERENCES turn_nodes(node_pk)        ON DELETE CASCADE,
    reference   TEXT    NOT NULL REFERENCES history_markers(reference) ON DELETE RESTRICT,
    PRIMARY KEY (node_pk, reference)
);

CREATE INDEX idx_turn_node_markers_reference
    ON turn_node_markers (reference);

-- `owner_replica_id` replaces legacy `process_id` so multi-replica recovery
-- checks `replica_leases` instead of assuming single-process ownership.
CREATE TABLE public_tool_executions (
    id                      TEXT        PRIMARY KEY,
    marker_reference        TEXT        NOT NULL UNIQUE
                                        REFERENCES history_markers(reference) ON DELETE RESTRICT,
    principal               TEXT        NOT NULL,
    source_kind             TEXT        NOT NULL CHECK (source_kind IN ('mcp', 'inference_run')),
    source_run_id           TEXT,
    owner_replica_id        TEXT        NOT NULL,
    handed_off_at           TIMESTAMPTZ,
    expires_at              TIMESTAMPTZ,
    retention_ms            BIGINT      NOT NULL CHECK (retention_ms >= 0),
    terminal_at             TIMESTAMPTZ,
    retention_started_at    TIMESTAMPTZ,
    CHECK (
        (source_kind = 'mcp' AND source_run_id IS NULL)
        OR (source_kind = 'inference_run' AND source_run_id IS NOT NULL)
    )
);

CREATE INDEX idx_public_tool_executions_expiry
    ON public_tool_executions (expires_at)
    WHERE expires_at IS NOT NULL;

CREATE INDEX idx_public_tool_executions_source
    ON public_tool_executions (source_run_id)
    WHERE source_run_id IS NOT NULL;

CREATE INDEX idx_public_tool_executions_owner_active
    ON public_tool_executions (owner_replica_id)
    WHERE terminal_at IS NULL;

CREATE TABLE tool_child_deliveries (
    child_id            TEXT    PRIMARY KEY,
    marker_reference    TEXT    NOT NULL REFERENCES history_markers(reference) ON DELETE CASCADE,
    generation_id       TEXT    NOT NULL
);

CREATE INDEX idx_tool_child_deliveries_marker
    ON tool_child_deliveries (marker_reference);

-- Absorbs legacy `native_compaction_gc` (`gc_candidate_at`) and
-- `native_compaction_atomic_checkpoints` (`atomic_checkpoint_id` with
-- composite MATCH SIMPLE FK to `vendor_atomic_checkpoints`).
CREATE TABLE native_compactions (
    id                      TEXT        PRIMARY KEY,
    principal               TEXT        NOT NULL,
    source_generation_id    TEXT        REFERENCES turn_nodes(id) ON DELETE RESTRICT,
    operation_id            TEXT        NOT NULL,
    payload                 JSONB       NOT NULL,
    created_at              TIMESTAMPTZ NOT NULL,
    pending_until           TIMESTAMPTZ,
    confirmed_at            TIMESTAMPTZ,
    gc_candidate_at         TIMESTAMPTZ,
    atomic_checkpoint_id    TEXT,
    FOREIGN KEY (principal, atomic_checkpoint_id)
        REFERENCES vendor_atomic_checkpoints(principal, checkpoint_id) ON DELETE RESTRICT,
    CHECK (confirmed_at IS NULL OR pending_until IS NULL)
);

CREATE INDEX idx_native_compactions_confirmed_at
    ON native_compactions (confirmed_at)
    WHERE confirmed_at IS NOT NULL;

CREATE INDEX idx_native_compactions_generation
    ON native_compactions (source_generation_id)
    WHERE source_generation_id IS NOT NULL;

CREATE INDEX idx_native_compactions_pending_until
    ON native_compactions (pending_until)
    WHERE pending_until IS NOT NULL;

CREATE INDEX idx_native_compactions_gc_candidate
    ON native_compactions (gc_candidate_at, id)
    WHERE gc_candidate_at IS NOT NULL;

CREATE INDEX idx_native_compactions_atomic_checkpoint
    ON native_compactions (principal, atomic_checkpoint_id)
    WHERE atomic_checkpoint_id IS NOT NULL;

CREATE TABLE native_compaction_sources (
    record_id   TEXT    NOT NULL REFERENCES native_compactions(id) ON DELETE CASCADE,
    source_id   TEXT    NOT NULL REFERENCES native_compactions(id) ON DELETE RESTRICT,
    PRIMARY KEY (record_id, source_id),
    CHECK (record_id <> source_id)
);

CREATE INDEX idx_native_compaction_sources_source
    ON native_compaction_sources (source_id);

CREATE TABLE native_compaction_states (
    record_id       TEXT    NOT NULL REFERENCES native_compactions(id) ON DELETE CASCADE,
    principal       TEXT    NOT NULL,
    native_identity TEXT,
    fingerprint     TEXT    NOT NULL,
    state_payload   JSONB   NOT NULL,
    PRIMARY KEY (record_id, fingerprint)
);

CREATE INDEX idx_native_compaction_states_fingerprint
    ON native_compaction_states (principal, fingerprint);

CREATE INDEX idx_native_compaction_states_identity
    ON native_compaction_states (principal, native_identity)
    WHERE native_identity IS NOT NULL;

CREATE TABLE turn_node_compactions (
    node_pk     BIGINT  NOT NULL REFERENCES turn_nodes(node_pk)    ON DELETE CASCADE,
    record_id   TEXT    NOT NULL REFERENCES native_compactions(id) ON DELETE RESTRICT,
    PRIMARY KEY (node_pk, record_id)
);

CREATE INDEX idx_turn_node_compactions_record
    ON turn_node_compactions (record_id);

-- Row-level lock anchor (`FOR SHARE` on admissions / `FOR NO KEY UPDATE` on
-- reset) eliminating un-isolated advisory lock `0x5374726150726f6d`.
CREATE TABLE prompt_admission_epoch (
    id      SMALLINT    PRIMARY KEY CHECK (id = 1),
    epoch   BIGINT      NOT NULL
);

-- Non-partitioned single-column `id TEXT PRIMARY KEY` is LOCKED by design (D1):
-- EE `ee_js_executions(admission_id) REFERENCES prompt_admissions(id) ON DELETE SET NULL`
-- (cross-CE FK #15) requires a single-column PK target. High-frequency retention
-- cleanup uses batched indexed deletes on `idx_prompt_admissions_created`.
CREATE TABLE prompt_admissions (
    id                          TEXT        PRIMARY KEY,
    principal                   TEXT        NOT NULL,
    parent_id                   TEXT,
    atomic_lineage_created      BOOLEAN     NOT NULL DEFAULT FALSE,
    ordinal                     BIGINT      NOT NULL CHECK (ordinal >= 0),
    user_turn_index             BIGINT      CHECK (user_turn_index IS NULL OR user_turn_index >= 0),
    dialogue_prompt_index       BIGINT      CHECK (dialogue_prompt_index IS NULL OR dialogue_prompt_index >= 0),
    history_count               BIGINT      NOT NULL CHECK (history_count >= 0),
    prefix_digest               TEXT        NOT NULL,
    controls_digest             TEXT        NOT NULL,
    created_at                  TIMESTAMPTZ NOT NULL,
    conversation_id             TEXT        NOT NULL,
    conversation_created_at     TIMESTAMPTZ NOT NULL,
    user_prompt_id              TEXT,
    user_prompt_created_at      TIMESTAMPTZ,
    logical_turn_id             TEXT        NOT NULL,
    logical_turn_created_at     TIMESTAMPTZ NOT NULL,
    context_window_id           TEXT,
    context_window_index        BIGINT      CHECK (context_window_index IS NULL OR context_window_index >= 0),
    UNIQUE (principal, id),
    FOREIGN KEY (principal, parent_id) REFERENCES prompt_admissions(principal, id) ON DELETE RESTRICT,
    CHECK (
        (ordinal = 0 AND user_prompt_id IS NULL AND user_prompt_created_at IS NULL)
        OR (ordinal > 0 AND user_prompt_id IS NOT NULL AND user_prompt_created_at IS NOT NULL)
    ),
    CHECK (ordinal = 0 OR (logical_turn_id = user_prompt_id AND logical_turn_created_at = user_prompt_created_at)),
    CHECK ((context_window_id IS NULL) = (context_window_index IS NULL))
);

CREATE INDEX idx_prompt_admissions_created
    ON prompt_admissions (created_at);

CREATE INDEX idx_prompt_admissions_parent
    ON prompt_admissions (parent_id)
    WHERE parent_id IS NOT NULL;

CREATE INDEX idx_prompt_admissions_prefix
    ON prompt_admissions (principal, controls_digest, history_count, prefix_digest);

CREATE TABLE history_retention_watermarks (
    name        TEXT        PRIMARY KEY,
    position    BIGINT      NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Absorbs single-request staging directly on `artifacts` (retiring legacy
-- `artifact_uploads` and `artifact_upload_parts` after ADR-0092).
-- Promotion `staging -> ready` uses PG 18 `RETURNING OLD.state, NEW.state`.
CREATE TABLE artifacts (
    id                  TEXT        PRIMARY KEY,
    principal           TEXT        NOT NULL,
    mime_type           TEXT        NOT NULL,
    size                BIGINT      NOT NULL CHECK (size >= 0),
    backend_key         TEXT        NOT NULL,
    state               TEXT        NOT NULL CHECK (state IN ('staging', 'ready')),
    -- [PG 18] Virtual generated column (zero storage overhead; not indexed).
    is_staged           BOOLEAN     GENERATED ALWAYS AS (state = 'staging') VIRTUAL,
    storage_backend     TEXT        NOT NULL DEFAULT 'internal',
    storage_endpoint    TEXT,
    storage_bucket      TEXT,
    content_digest      TEXT,
    staging_expires_at  TIMESTAMPTZ,
    expires_at          TIMESTAMPTZ NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (state = 'staging' OR staging_expires_at IS NULL)
);

CREATE UNIQUE INDEX idx_artifacts_content_digest
    ON artifacts (content_digest)
    WHERE content_digest IS NOT NULL;

CREATE INDEX idx_artifacts_expiry
    ON artifacts (expires_at);

CREATE INDEX idx_artifacts_principal_staging
    ON artifacts (principal, staging_expires_at)
    WHERE state = 'staging';

CREATE TABLE artifact_download_grants (
    token_hash  TEXT        PRIMARY KEY,
    artifact_id TEXT        NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    expires_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_artifact_download_grants_hold
    ON artifact_download_grants (artifact_id, expires_at);

-- Unified derivative cache merging legacy `media_derivatives` (`kind = 'media'`)
-- and `audio_transcript_derivatives` (`kind = 'audio_transcript'`).
CREATE TABLE artifact_derivatives (
    source_artifact_id      TEXT        NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    derivative_kind         TEXT        NOT NULL CHECK (derivative_kind IN ('media', 'audio_transcript')),
    scope_principal         TEXT        NOT NULL CHECK (length(btrim(scope_principal)) > 0),
    derivative_key          TEXT        NOT NULL CHECK (length(btrim(derivative_key)) > 0),
    derivative_artifact_id  TEXT        NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    stt_route_id            TEXT        CHECK (stt_route_id IS NULL OR length(btrim(stt_route_id)) > 0),
    params_hash             TEXT        CHECK (params_hash IS NULL OR length(btrim(params_hash)) > 0),
    audio_duration_ms       BIGINT      CHECK (audio_duration_ms IS NULL OR audio_duration_ms >= 0),
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (source_artifact_id, derivative_kind, scope_principal, derivative_key),
    CHECK (
        (derivative_kind = 'media' AND stt_route_id IS NULL AND params_hash IS NULL AND audio_duration_ms IS NULL)
        OR (derivative_kind = 'audio_transcript' AND stt_route_id IS NOT NULL AND params_hash IS NOT NULL)
    )
);

CREATE INDEX idx_artifact_derivatives_derivative
    ON artifact_derivatives (derivative_artifact_id);

CREATE TABLE worker_transfer_grants (
    token_hash                  TEXT        PRIMARY KEY CHECK (length(btrim(token_hash)) > 0),
    direction                   TEXT        NOT NULL CHECK (direction IN ('download', 'upload')),
    worker_id                   TEXT        NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    task_id                     TEXT        NOT NULL CHECK (length(btrim(task_id)) > 0),
    principal                   TEXT        CHECK (principal IS NULL OR length(btrim(principal)) > 0),
    source_kind                 TEXT        CHECK (source_kind IS NULL OR source_kind IN ('artifact', 'ephemeral_file')),
    artifact_id                 TEXT        REFERENCES artifacts(id) ON DELETE CASCADE,
    ephemeral_key               TEXT        CHECK (ephemeral_key IS NULL OR length(btrim(ephemeral_key)) > 0),
    max_bytes                   BIGINT      CHECK (max_bytes IS NULL OR max_bytes > 0),
    allowed_mime_prefixes_json  JSONB       CHECK (allowed_mime_prefixes_json IS NULL OR jsonb_typeof(allowed_mime_prefixes_json) = 'array'),
    status                      TEXT        NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'consumed', 'revoked')),
    upload_receipt              TEXT        UNIQUE CHECK (upload_receipt IS NULL OR length(btrim(upload_receipt)) > 0),
    result_artifact_id          TEXT        REFERENCES artifacts(id) ON DELETE SET NULL,
    expires_at                  TIMESTAMPTZ NOT NULL,
    created_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    consumed_at                 TIMESTAMPTZ,
    CHECK (
        (direction = 'download'
            AND source_kind IS NOT NULL
            AND ((source_kind = 'artifact' AND artifact_id IS NOT NULL AND ephemeral_key IS NULL)
                OR (source_kind = 'ephemeral_file' AND artifact_id IS NULL AND ephemeral_key IS NOT NULL))
            AND max_bytes IS NULL
            AND allowed_mime_prefixes_json IS NULL
            AND upload_receipt IS NULL
            AND result_artifact_id IS NULL)
        OR (direction = 'upload'
            AND source_kind IS NULL
            AND artifact_id IS NULL
            AND ephemeral_key IS NULL
            AND principal IS NOT NULL
            AND max_bytes IS NOT NULL
            AND allowed_mime_prefixes_json IS NOT NULL)
    )
);

CREATE INDEX idx_worker_transfer_grants_ephemeral
    ON worker_transfer_grants (ephemeral_key)
    WHERE ephemeral_key IS NOT NULL;

CREATE INDEX idx_worker_transfer_grants_expires
    ON worker_transfer_grants (expires_at);

CREATE INDEX idx_worker_transfer_grants_task
    ON worker_transfer_grants (worker_id, task_id);

CREATE TABLE credential_custom_rules (
    id          TEXT        PRIMARY KEY,
    project_id  TEXT        REFERENCES projects(id) ON DELETE CASCADE,
    name        TEXT        NOT NULL,
    description TEXT        NOT NULL,
    enabled     BOOLEAN     NOT NULL,
    spec        JSONB       NOT NULL CHECK (jsonb_typeof(spec) = 'object'),
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL
);

-- Eliminates legacy `LOCK TABLE credential_custom_rules IN SHARE ROW EXCLUSIVE MODE`
-- at `stravia-credential-protection/src/custom.rs:264`.
CREATE UNIQUE INDEX idx_credential_custom_rules_project_name_lower
    ON credential_custom_rules (project_id, lower(btrim(name)))
    WHERE project_id IS NOT NULL;

CREATE UNIQUE INDEX idx_credential_custom_rules_global_name_lower
    ON credential_custom_rules (lower(btrim(name)))
    WHERE project_id IS NULL;

-- Absorbs legacy `redaction_mapping_gc` via `gc_candidate_at`.
CREATE TABLE reversible_redaction_mappings (
    reference           TEXT        PRIMARY KEY,
    principal           TEXT        NOT NULL,
    secret              TEXT        NOT NULL,
    published_at        TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL,
    last_detected_at    TIMESTAMPTZ NOT NULL,
    rule_ids            JSONB       NOT NULL DEFAULT '[]'::jsonb
                                    CHECK (jsonb_typeof(rule_ids) = 'array'),
    pending_until       TIMESTAMPTZ,
    gc_candidate_at     TIMESTAMPTZ,
    CHECK (published_at IS NULL OR pending_until IS NULL)
);

CREATE INDEX idx_reversible_redaction_mappings_principal_pending
    ON reversible_redaction_mappings (principal, pending_until)
    WHERE pending_until IS NOT NULL;

CREATE INDEX idx_reversible_redaction_mappings_last_detected
    ON reversible_redaction_mappings (last_detected_at);

CREATE INDEX idx_reversible_redaction_mappings_gc_candidate
    ON reversible_redaction_mappings (gc_candidate_at, reference)
    WHERE gc_candidate_at IS NOT NULL;

CREATE TABLE turn_node_redaction_mappings (
    node_pk     BIGINT  NOT NULL REFERENCES turn_nodes(node_pk)                    ON DELETE CASCADE,
    reference   TEXT    NOT NULL REFERENCES reversible_redaction_mappings(reference) ON DELETE RESTRICT,
    PRIMARY KEY (node_pk, reference)
);

CREATE INDEX idx_turn_node_redaction_mappings_reference
    ON turn_node_redaction_mappings (reference);


-- ============================================================================
-- SECTION 6: OBSERVATION, BILLING, SPEND LEDGERS, ROLLUPS & HISTORY RECALL
-- (17 tables: 12 daily co-partitioned `partition_day` tables + 1 monthly
--  `billing_entries` + 4 non-partitioned durable ledger/outbox/rollup tables)
-- ============================================================================
-- O(1) Partition Retention DETACH Order (reverse FK dependency order):
--   1. observation_event_contents -> observation_events
--   2. history_search_segments -> history_search_interactions
--   3. credential_mapping_reuses -> observation_ephemeral_refs -> observation_tail_sources
--   4. target_attempt_observations -> model_turn_observations -> inference_run_observations
--   5. rejected_request_observations -> interaction_observations
-- Because all 12 tables share `partition_day DATE`, detaching child partitions
-- before parent partitions lets PostgreSQL verify 0 incoming FK rows in O(1)
-- via partition pruning without scanning remaining partitions.

CREATE TABLE interaction_observations (
    partition_day               DATE        NOT NULL,
    id                          TEXT        NOT NULL,
    principal                   TEXT        NOT NULL,
    api_key_id                  TEXT,
    api_key_name                TEXT,
    project_id                  TEXT,
    project_name                TEXT,
    cli_user_id                 TEXT,
    generation_root_id          TEXT,
    -- Cross-midnight parent lineage is nullable without cross-partition FK so
    -- older `partition_day` partitions detach cleanly in O(1).
    parent_interaction_id       TEXT,
    root_id                     TEXT        NOT NULL,
    root_run_id                 TEXT        NOT NULL,
    first_route_id              TEXT        NOT NULL,
    first_model_display_name    TEXT,
    status                      TEXT        NOT NULL,
    owner_replica_id            TEXT,
    started_at                  TIMESTAMPTZ NOT NULL,
    last_active_at              TIMESTAMPTZ NOT NULL,
    observation_gap             BOOLEAN     NOT NULL DEFAULT FALSE,
    last_event_sequence         BIGINT      NOT NULL DEFAULT 0,
    input_sequence              BIGINT,
    PRIMARY KEY (partition_day, id)
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_interaction_observations_id
    ON interaction_observations (id);

CREATE INDEX idx_interaction_observations_project
    ON interaction_observations (project_id)
    WHERE project_id IS NOT NULL;

CREATE INDEX idx_interaction_observations_activity
    ON interaction_observations (last_active_at, id);

CREATE INDEX idx_interaction_observations_filter
    ON interaction_observations (status, api_key_name, last_active_at DESC);

CREATE INDEX idx_interaction_observations_parent
    ON interaction_observations (parent_interaction_id)
    WHERE parent_interaction_id IS NOT NULL;

CREATE INDEX idx_interaction_observations_principal_activity
    ON interaction_observations (principal, last_active_at DESC, id);

CREATE INDEX idx_interaction_observations_window
    ON interaction_observations (root_id, last_active_at DESC, id);

CREATE INDEX idx_interaction_observations_owner_active
    ON interaction_observations (owner_replica_id)
    WHERE owner_replica_id IS NOT NULL AND status IN ('running', 'waiting_client');

CREATE TABLE inference_run_observations (
    partition_day           DATE        NOT NULL,
    id                      TEXT        NOT NULL,
    interaction_id          TEXT        NOT NULL,
    parent_run_id           TEXT,
    generation_node_id      TEXT,
    generation_parent_id    TEXT,
    ingress_protocol        TEXT        NOT NULL,
    route_id                TEXT        NOT NULL,
    model_display_name      TEXT,
    status                  TEXT        NOT NULL,
    terminal_reason         TEXT,
    user_interrupted        BOOLEAN     NOT NULL DEFAULT FALSE,
    background_active       BIGINT      NOT NULL DEFAULT 0 CHECK (background_active >= 0),
    debug_enabled           BOOLEAN     NOT NULL,
    client_output_committed BOOLEAN     NOT NULL DEFAULT FALSE,
    started_at              TIMESTAMPTZ NOT NULL,
    last_active_at          TIMESTAMPTZ NOT NULL,
    finished_at             TIMESTAMPTZ,
    last_event_sequence     BIGINT      NOT NULL DEFAULT 0,
    failure_json            JSONB,
    request_model           TEXT,
    delivery_completed_at   TIMESTAMPTZ,
    rejected_before_target  BOOLEAN     NOT NULL DEFAULT FALSE,
    grouping_reason         TEXT,
    PRIMARY KEY (partition_day, id),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, parent_run_id)  REFERENCES inference_run_observations(partition_day, id) ON DELETE SET NULL
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_inference_runs_id
    ON inference_run_observations (id);

CREATE INDEX idx_inference_runs_interaction
    ON inference_run_observations (interaction_id, started_at, id);

CREATE INDEX idx_inference_runs_generation
    ON inference_run_observations (generation_node_id)
    WHERE generation_node_id IS NOT NULL;

CREATE INDEX idx_inference_runs_parent
    ON inference_run_observations (parent_run_id)
    WHERE parent_run_id IS NOT NULL;

CREATE INDEX idx_inference_runs_failed_window
    ON inference_run_observations (started_at DESC, id)
    WHERE status = 'failed';

CREATE INDEX idx_inference_runs_waiting_active
    ON inference_run_observations (last_active_at)
    WHERE status = 'waiting_client';

CREATE TABLE model_turn_observations (
    partition_day           DATE        NOT NULL,
    id                      TEXT        NOT NULL,
    run_id                  TEXT        NOT NULL,
    interaction_id          TEXT        NOT NULL,
    route_id                TEXT        NOT NULL,
    model_display_name      TEXT,
    api_key_id              TEXT,
    api_key_name            TEXT,
    project_id              TEXT,
    project_name            TEXT,
    route_purpose           TEXT        CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')),
    status                  TEXT        NOT NULL,
    started_at              TIMESTAMPTZ NOT NULL,
    finished_at             TIMESTAMPTZ,
    last_event_sequence     BIGINT      NOT NULL,
    estimated_input_tokens  BIGINT      CHECK (estimated_input_tokens IS NULL OR estimated_input_tokens >= 0),
    PRIMARY KEY (partition_day, id),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, run_id)         REFERENCES inference_run_observations(partition_day, id) ON DELETE CASCADE
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_model_turns_interaction
    ON model_turn_observations (interaction_id, started_at, id);

CREATE INDEX idx_model_turns_run_status
    ON model_turn_observations (run_id, status);

CREATE INDEX idx_model_turns_project
    ON model_turn_observations (project_id)
    WHERE project_id IS NOT NULL;

-- All 5 legacy `NOT VALID` constraints (`docs/database/postgres.sql:5365-5397`)
-- are promoted to valid Day-1 inline CHECK constraints (0 `NOT VALID`).
CREATE TABLE target_attempt_observations (
    partition_day           DATE        NOT NULL,
    id                      TEXT        NOT NULL,
    model_turn_id           TEXT        NOT NULL,
    run_id                  TEXT        NOT NULL,
    interaction_id          TEXT        NOT NULL,
    target_id               TEXT        NOT NULL,
    backend_kind            TEXT        NOT NULL DEFAULT 'provider'
                                        CHECK (backend_kind IN ('provider', 'worker')),
    provider_id             TEXT,
    provider_name           TEXT,
    worker_id               TEXT,
    worker_name             TEXT,
    engine_id               TEXT,
    upstream_model          TEXT        NOT NULL,
    protocol                TEXT        NOT NULL,
    route_purpose           TEXT        CHECK (route_purpose IS NULL OR route_purpose IN ('inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank')),
    project_id              TEXT,
    status                  TEXT        NOT NULL,
    status_code             BIGINT,
    error_code              TEXT,
    error_source            TEXT,
    error_message           TEXT,
    upstream_error_code     TEXT,
    started_at              TIMESTAMPTZ NOT NULL,
    finished_at             TIMESTAMPTZ,
    duration_ms             BIGINT,
    first_token_ms          BIGINT,
    input_tokens            BIGINT,
    output_tokens           BIGINT,
    cache_read_tokens       BIGINT,
    cache_write_tokens      BIGINT,
    reasoning_tokens        BIGINT,
    image_count             BIGINT      CHECK (image_count IS NULL OR image_count >= 0),
    input_characters        BIGINT      CHECK (input_characters IS NULL OR input_characters >= 0),
    audio_duration_ms       BIGINT      CHECK (audio_duration_ms IS NULL OR audio_duration_ms >= 0),
    usage_recorded          BOOLEAN     NOT NULL DEFAULT FALSE,
    last_event_sequence     BIGINT      NOT NULL,
    cost_basis              TEXT,
    cost_usd_nanos          BIGINT,
    cost_custom_nanos       BIGINT,
    billing_state           TEXT,
    billing_usd_nanos       BIGINT,
    billing_custom_nanos    BIGINT,
    PRIMARY KEY (partition_day, id),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, run_id)         REFERENCES inference_run_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, model_turn_id)  REFERENCES model_turn_observations(partition_day, id) ON DELETE CASCADE,
    CHECK (
        (backend_kind = 'provider'
            AND provider_id IS NOT NULL
            AND provider_name IS NOT NULL
            AND worker_id IS NULL
            AND worker_name IS NULL
            AND engine_id IS NULL)
        OR (backend_kind = 'worker'
            AND provider_id IS NULL
            AND provider_name IS NULL
            AND worker_id IS NOT NULL AND length(btrim(worker_id)) > 0
            AND worker_name IS NOT NULL AND length(btrim(worker_name)) > 0
            AND engine_id IS NOT NULL AND length(btrim(engine_id)) > 0)
    )
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_target_attempts_turn
    ON target_attempt_observations (model_turn_id, started_at, id);

CREATE INDEX idx_target_attempts_interaction
    ON target_attempt_observations (interaction_id);

CREATE INDEX idx_target_attempts_run_status
    ON target_attempt_observations (run_id, status);

CREATE INDEX idx_target_attempts_analytics
    ON target_attempt_observations (started_at, provider_id, upstream_model, target_id, status);

CREATE INDEX idx_target_attempts_worker_started
    ON target_attempt_observations (worker_id, started_at DESC)
    WHERE backend_kind = 'worker';

CREATE INDEX idx_target_attempts_upstream_error_window
    ON target_attempt_observations (started_at DESC, id)
    WHERE status = 'failed' AND error_source = 'upstream';

CREATE TABLE rejected_request_observations (
    partition_day       DATE        NOT NULL,
    id                  TEXT        NOT NULL,
    occurred_at         TIMESTAMPTZ NOT NULL,
    started_at          TIMESTAMPTZ,
    duration_ms         BIGINT,
    method              TEXT        NOT NULL,
    path                TEXT        NOT NULL,
    ingress_protocol    TEXT        NOT NULL,
    stage               TEXT        NOT NULL,
    code                TEXT        NOT NULL,
    status_code         BIGINT      NOT NULL,
    debug_enabled       BOOLEAN     NOT NULL,
    last_event_sequence BIGINT      NOT NULL,
    failure_json        JSONB,
    request_model       TEXT,
    api_key_id          TEXT,
    api_key_name        TEXT,
    project_id          TEXT,
    project_name        TEXT,
    PRIMARY KEY (partition_day, id)
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_rejected_requests_project
    ON rejected_request_observations (project_id)
    WHERE project_id IS NOT NULL;

CREATE INDEX idx_rejected_requests_window
    ON rejected_request_observations (occurred_at DESC, id);

CREATE INDEX idx_rejected_requests_client_error_window
    ON rejected_request_observations (COALESCE(started_at, occurred_at) DESC, id)
    WHERE status_code <> 499
      AND code <> ALL (ARRAY['request_aborted', 'cancelled', 'client_disconnected']);

-- Lock-free concurrent append event log:
--   * `sequence` uses lock-free PG IDENTITY (CACHE 64), eliminating legacy
--     global `pg_advisory_xact_lock('observation_event_sequence')` serialization.
--   * `commit_xid` (`XID8`) enables lock-free watermark catch-up via
--     `pg_snapshot_xmin(pg_current_snapshot())` for both `history_search` and
--     the future `ContentChangeStream` seam (memory/RAG).
CREATE TABLE observation_events (
    partition_day   DATE        NOT NULL,
    sequence        BIGINT      GENERATED ALWAYS AS IDENTITY (CACHE 64),
    commit_xid      XID8        NOT NULL DEFAULT pg_current_xact_id(),
    occurred_at     TIMESTAMPTZ NOT NULL,
    interaction_id  TEXT,
    run_id          TEXT,
    rejection_id    TEXT,
    kind            TEXT        NOT NULL,
    tool_id         TEXT,
    operation_id    TEXT,
    attrs           BYTEA,
    model_turn_id   TEXT,
    attempt_id      TEXT,
    item_ordinal    BIGINT,
    complete        BOOLEAN,
    envelope        BYTEA,
    PRIMARY KEY (sequence, partition_day),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, run_id)         REFERENCES inference_run_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, rejection_id)   REFERENCES rejected_request_observations(partition_day, id) ON DELETE CASCADE,
    CHECK (
        (item_ordinal IS NULL AND complete IS NULL AND model_turn_id IS NULL AND attempt_id IS NULL AND envelope IS NULL)
        OR (item_ordinal IS NOT NULL AND item_ordinal >= 0 AND complete IS NOT NULL AND interaction_id IS NOT NULL AND run_id IS NOT NULL AND kind IN ('model_thinking', 'client_visible_content'))
    )
) PARTITION BY RANGE (partition_day);

-- Pre-compressed via `stravia_observation::storage_codec` (zstd); skip redundant
-- PG TOAST compression. Applied on parent before Section 9 partition bootstrap so
-- all leaf partitions automatically inherit `attstorage = 'e'` (verified on PG 18.7).
ALTER TABLE observation_events ALTER COLUMN attrs SET STORAGE EXTERNAL;
ALTER TABLE observation_events ALTER COLUMN envelope SET STORAGE EXTERNAL;

CREATE INDEX idx_observation_events_commit_xid
    ON observation_events (commit_xid, sequence);

CREATE INDEX idx_observation_events_interaction
    ON observation_events (interaction_id, sequence)
    WHERE interaction_id IS NOT NULL;

CREATE INDEX idx_observation_events_run
    ON observation_events (run_id, sequence)
    WHERE run_id IS NOT NULL;

CREATE INDEX idx_observation_events_rejection
    ON observation_events (rejection_id, sequence)
    WHERE rejection_id IS NOT NULL;

CREATE INDEX idx_observation_events_operation
    ON observation_events (operation_id, sequence)
    WHERE operation_id IS NOT NULL;

CREATE INDEX idx_observation_events_tool
    ON observation_events (tool_id, sequence)
    WHERE tool_id IS NOT NULL;

CREATE INDEX idx_observation_events_context_kinds
    ON observation_events (interaction_id, sequence)
    WHERE kind IN ('compaction_operation', 'native_compaction_associated', 'retained_tail_associated');

CREATE INDEX idx_observation_events_visible
    ON observation_events (interaction_id, sequence)
    WHERE kind = 'client_visible_content' AND item_ordinal IS NOT NULL;

CREATE INDEX idx_observation_events_credential_hit
    ON observation_events (sequence DESC)
    WHERE kind = 'credential_mappings_created';

CREATE TABLE observation_event_contents (
    partition_day   DATE    NOT NULL,
    sequence        BIGINT  NOT NULL,
    ordinal         BIGINT  NOT NULL CHECK (ordinal >= 0),
    content_id      BIGINT  NOT NULL REFERENCES contents(id) ON DELETE RESTRICT,
    tool_id         TEXT,
    is_error        BOOLEAN,
    PRIMARY KEY (sequence, ordinal, partition_day),
    FOREIGN KEY (sequence, partition_day) REFERENCES observation_events(sequence, partition_day) ON DELETE CASCADE,
    CHECK ((tool_id IS NULL) = (is_error IS NULL))
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_observation_event_contents_content
    ON observation_event_contents (content_id);

CREATE INDEX idx_observation_event_contents_tool
    ON observation_event_contents (tool_id, sequence)
    WHERE tool_id IS NOT NULL;

-- Merges legacy `observation_delivered_markers` (`ref_kind = 1`) and
-- `observation_pending_tools` (`ref_kind = 2`).
-- PK ordering `(principal, ref_kind, ref_key, run_id, partition_day)` covers
-- `(principal, ref_kind, ref_key)` lookups without legacy duplicate
-- `observation_pending_tools_lookup_idx`.
CREATE TABLE observation_ephemeral_refs (
    partition_day   DATE        NOT NULL,
    principal       TEXT        NOT NULL,
    ref_kind        SMALLINT    NOT NULL CHECK (ref_kind IN (1, 2)), -- 1=delivered_marker, 2=pending_tool
    ref_key         TEXT        NOT NULL,
    run_id          TEXT        NOT NULL,
    interaction_id  TEXT        NOT NULL,
    expires_at      TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (principal, ref_kind, ref_key, run_id, partition_day),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, run_id)         REFERENCES inference_run_observations(partition_day, id) ON DELETE CASCADE
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_observation_ephemeral_refs_expiry
    ON observation_ephemeral_refs (expires_at);

CREATE INDEX idx_observation_ephemeral_refs_interaction
    ON observation_ephemeral_refs (interaction_id);

CREATE INDEX idx_observation_ephemeral_refs_run
    ON observation_ephemeral_refs (run_id);

CREATE TABLE observation_tail_sources (
    partition_day       DATE        NOT NULL,
    run_id              TEXT        NOT NULL,
    interaction_id      TEXT        NOT NULL,
    principal           TEXT        NOT NULL,
    last_unit_hash      TEXT        NOT NULL,
    generation_node_id  TEXT,
    expires_at          TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (run_id, partition_day),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE,
    FOREIGN KEY (partition_day, run_id)         REFERENCES inference_run_observations(partition_day, id) ON DELETE CASCADE
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_observation_tail_sources_expiry
    ON observation_tail_sources (expires_at);

CREATE INDEX idx_observation_tail_sources_hash
    ON observation_tail_sources (principal, last_unit_hash);

CREATE INDEX idx_observation_tail_sources_interaction
    ON observation_tail_sources (interaction_id);

-- Co-partitioned with `interaction_observations` so O(1) partition drop never
-- blocks on FK validation against unpartitioned reuse rows.
CREATE TABLE credential_mapping_reuses (
    partition_day   DATE        NOT NULL,
    marker          TEXT        NOT NULL,
    interaction_id  TEXT        NOT NULL,
    run_id          TEXT,
    source_type     TEXT        NOT NULL,
    tool_id         TEXT        NOT NULL DEFAULT '',
    latest_input    BOOLEAN     NOT NULL DEFAULT FALSE,
    last_reused_at  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (marker, interaction_id, source_type, tool_id, latest_input, partition_day),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_credential_mapping_reuses_interaction
    ON credential_mapping_reuses (interaction_id);

-- Merges legacy `history_search_progress` with new interaction-level merged
-- `tsvector` summary (`merged_tokens`) for O(log N) cross-event AND recall.
CREATE TABLE history_search_interactions (
    partition_day       DATE        NOT NULL,
    interaction_id      TEXT        NOT NULL,
    principal           TEXT        NOT NULL,
    root_id             TEXT        NOT NULL,
    occurred_at         TIMESTAMPTZ NOT NULL,
    last_event_sequence BIGINT      NOT NULL DEFAULT 0,
    last_commit_xid     XID8        NOT NULL DEFAULT '0'::xid8,
    indexed_terminal    BOOLEAN     NOT NULL DEFAULT FALSE,
    segment_count       INTEGER     NOT NULL DEFAULT 0 CHECK (segment_count >= 0),
    truncated           BOOLEAN     NOT NULL DEFAULT FALSE,
    merged_tokens       TSVECTOR    NOT NULL DEFAULT ''::tsvector,
    PRIMARY KEY (partition_day, interaction_id),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_history_search_interactions_scope
    ON history_search_interactions (principal, root_id, occurred_at DESC, interaction_id);

-- [PG 18 + btree_gin] Composite GIN `(principal, merged_tokens)` isolates posting
-- lists per principal inside the GIN index before heap fetch, eliminating noisy-neighbor
-- scans on common words. `gin_pending_list_limit = 512` (512 KiB) caps synchronous
-- pending-list flush tail latency; background jobs should periodically run
-- `SELECT gin_clean_pending_list(<leaf_index>)` on active daily leaf partitions
-- (leaf indexes via `pg_inherits`, NOT the partitioned parent virtual index).
-- Note: `simple` tsvector has no built-in CJK word segmentation; CJK recall relies
-- on application pre-tokenization or the pluggable `HistorySearchIndexBackend` seam.
CREATE INDEX idx_history_search_interactions_tokens
    ON history_search_interactions USING GIN (principal, merged_tokens)
    WITH (fastupdate = on, gin_pending_list_limit = 512);

CREATE TABLE history_search_segments (
    partition_day   DATE        NOT NULL,
    id              BIGINT      GENERATED ALWAYS AS IDENTITY,
    interaction_id  TEXT        NOT NULL,
    principal       TEXT        NOT NULL,
    root_id         TEXT        NOT NULL,
    event_sequence  BIGINT      NOT NULL,
    segment_ordinal BIGINT      NOT NULL CHECK (segment_ordinal >= 0),
    role_weight     INTEGER     NOT NULL,
    occurred_at     TIMESTAMPTZ NOT NULL,
    byte_start      BIGINT      NOT NULL CHECK (byte_start >= 0),
    byte_end        BIGINT      NOT NULL CHECK (byte_end >= byte_start),
    tokens          TSVECTOR    NOT NULL,
    PRIMARY KEY (partition_day, id),
    UNIQUE (partition_day, event_sequence, segment_ordinal),
    FOREIGN KEY (partition_day, interaction_id) REFERENCES interaction_observations(partition_day, id) ON DELETE CASCADE
) PARTITION BY RANGE (partition_day);

CREATE INDEX idx_history_search_segments_interaction
    ON history_search_segments (interaction_id);

CREATE INDEX idx_history_search_segments_scope
    ON history_search_segments (principal, root_id, interaction_id);

-- [PG 18 + btree_gin] Composite GIN `(principal, tokens)` isolates per-principal
-- posting lists and caps pending-list flush tail latency at 512 KiB.
CREATE INDEX idx_history_search_segments_tokens
    ON history_search_segments USING GIN (principal, tokens)
    WITH (fastupdate = on, gin_pending_list_limit = 512);

-- Immutable partitioned billing ledger replacing ADR-0085 observation triggers.
-- Captures `owner_user_id` snapshot at settlement time (developer/operator API key
-- owner ONLY — never external end-users), eliminating legacy
-- `deleted_personal_key_owners` table, `personal_key_owners` view, and
-- `retain_personal_key_owner` trigger.
CREATE TABLE billing_entries (
    -- [PG 18] Native RFC 9562 time-ordered UUIDv7 default.
    id                          UUID        NOT NULL DEFAULT uuidv7(),
    charged_at                  TIMESTAMPTZ NOT NULL,
    -- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] Multi-tenant isolation key.
    tenant_id                   TEXT        NOT NULL DEFAULT 'default'
                                            CHECK (length(btrim(tenant_id)) > 0),
    attempt_id                  TEXT        NOT NULL,
    interaction_id              TEXT        NOT NULL,
    run_id                      TEXT        NOT NULL,
    api_key_id                  TEXT,
    project_id                  TEXT,
    -- Developer / backoffice operator API key owner ONLY (never external end-users).
    owner_user_id               TEXT,
    -- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] External end-user & billing scope dimensions.
    end_user_id                 TEXT        CHECK (end_user_id IS NULL OR length(btrim(end_user_id)) > 0),
    billing_scope_kind          SMALLINT    CHECK (billing_scope_kind IS NULL OR billing_scope_kind IN (1, 2)), -- 1=project, 2=pool
    billing_scope_id            TEXT        CHECK (billing_scope_id IS NULL OR length(btrim(billing_scope_id)) > 0),
    backend_kind                TEXT        NOT NULL CHECK (backend_kind IN ('provider', 'worker')),
    provider_id                 TEXT,
    worker_id                   TEXT,
    route_id                    TEXT        NOT NULL,
    upstream_model              TEXT        NOT NULL,
    cost_basis                  TEXT,
    cost_usd_nanos              BIGINT,
    cost_custom_nanos           BIGINT,
    billing_state               TEXT        NOT NULL,
    billing_custom_nanos        BIGINT      NOT NULL DEFAULT 0,
    billing_usd_unconverted_nanos BIGINT    NOT NULL DEFAULT 0,
    PRIMARY KEY (charged_at, id),
    UNIQUE (charged_at, attempt_id),
    CHECK ((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))
) PARTITION BY RANGE (charged_at);

CREATE INDEX idx_billing_entries_api_key
    ON billing_entries (api_key_id, charged_at DESC)
    WHERE api_key_id IS NOT NULL;

CREATE INDEX idx_billing_entries_project
    ON billing_entries (project_id, charged_at DESC)
    WHERE project_id IS NOT NULL;

CREATE INDEX idx_billing_entries_owner_user
    ON billing_entries (owner_user_id, charged_at DESC)
    WHERE owner_user_id IS NOT NULL;

-- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] Zero write/disk overhead while end_user_id IS NULL.
CREATE INDEX idx_billing_entries_end_user
    ON billing_entries (tenant_id, end_user_id, charged_at DESC)
    WHERE end_user_id IS NOT NULL;

-- Protected non-recomputable financial quota/spend ledger merging legacy
-- `api_key_spend` (`owner_kind = 1`), `project_spend` (`owner_kind = 2`), and
-- `user_spend` (`owner_kind = 3`, developer/operator ONLY), plus reserved
-- external end-user scopes:
--   4 = end_user_in_project  [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]
--   5 = end_user_in_pool     [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]
-- Hard Rule: External end-users MUST NEVER use unscoped global `owner_kind = 3`
-- (bare `user_id`); real prepaid balances live in EE `ee_wallets` (`[RESERVED]`).
-- Updated in application transaction with deterministic `(owner_kind, owner_id)`
-- lock ordering and PG 18 `RETURNING OLD, NEW`.
-- Deletion of an `api_key` or `project` cleans its row in the same store tx.
CREATE TABLE spend_ledgers (
    owner_kind                  SMALLINT    NOT NULL CHECK (owner_kind IN (1, 2, 3, 4, 5)),
    owner_id                    TEXT        NOT NULL CHECK (length(btrim(owner_id)) > 0),
    -- Spend limit for `owner_kind IN (3, 4, 5)`; api_key (1) and project (2)
    -- limits live on `api_keys.spend_limit_nanos` / `projects.spend_limit_nanos`.
    spend_limit_nanos           BIGINT      CHECK (spend_limit_nanos IS NULL OR spend_limit_nanos > 0),
    spent_custom_nanos          BIGINT      NOT NULL DEFAULT 0,
    spent_usd_unconverted_nanos BIGINT      NOT NULL DEFAULT 0,
    reset_at                    TIMESTAMPTZ,
    reset_policy                JSONB       CHECK (reset_policy IS NULL OR jsonb_typeof(reset_policy) = 'object'),
    next_reset_at               TIMESTAMPTZ,
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_kind, owner_id),
    CHECK (owner_kind IN (3, 4, 5) OR spend_limit_nanos IS NULL)
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

CREATE INDEX idx_spend_ledgers_next_reset
    ON spend_ledgers (next_reset_at)
    WHERE next_reset_at IS NOT NULL;

-- Durable micro-batch delta queue replacing 25 legacy stats triggers and 4
-- trigger helper tables (`stats_usage_batch`, `stats_usage_batch_sources`,
-- `stats_usage_checkpoints`, `stats_model_facts`).
-- Consumed by Rollup Worker via `SELECT ... FOR UPDATE SKIP LOCKED`.
CREATE TABLE stats_rollup_outbox (
    id              BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    commit_xid      XID8        NOT NULL DEFAULT pg_current_xact_id(),
    source_kind     SMALLINT    NOT NULL CHECK (source_kind IN (1, 2, 3, 4)), -- 1=run, 2=turn, 3=attempt, 4=rejection
    source_id       TEXT        NOT NULL,
    bucket_start    TIMESTAMPTZ NOT NULL,
    payload         JSONB       NOT NULL CHECK (jsonb_typeof(payload) = 'object'),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Protected non-recomputable historical 15-minute usage rollups (migrated
-- losslessly from legacy `stats_usage_buckets`). Immune to observation
-- partition drops (0 source-table triggers).
CREATE TABLE usage_rollups_15m (
    scope                           TEXT        NOT NULL,
    identity                        TEXT        NOT NULL,
    bucket_start                    TIMESTAMPTZ NOT NULL,
    -- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] Multi-tenant isolation key.
    tenant_id                       TEXT        NOT NULL DEFAULT 'default'
                                                CHECK (length(btrim(tenant_id)) > 0),
    entity_id                       TEXT,
    -- Developer / backoffice operator personal API key owner snapshot ONLY
    -- (eliminates `personal_key_owners` view and `deleted_personal_key_owners` table;
    -- never populated with external end-user IDs).
    owner_user_id                   TEXT,
    -- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] External end-user & billing scope dimensions.
    end_user_id                     TEXT        CHECK (end_user_id IS NULL OR length(btrim(end_user_id)) > 0),
    billing_scope_kind              SMALLINT    CHECK (billing_scope_kind IS NULL OR billing_scope_kind IN (1, 2)), -- 1=project, 2=pool
    billing_scope_id                TEXT        CHECK (billing_scope_id IS NULL OR length(btrim(billing_scope_id)) > 0),
    label                           TEXT        NOT NULL,
    request_count                   BIGINT      NOT NULL DEFAULT 0,
    terminal_request_count          BIGINT      NOT NULL DEFAULT 0,
    failed_request_count            BIGINT      NOT NULL DEFAULT 0,
    recovered_request_count         BIGINT      NOT NULL DEFAULT 0,
    recovery_known_request_count    BIGINT      NOT NULL DEFAULT 0,
    upstream_request_count          BIGINT      NOT NULL DEFAULT 0,
    upstream_error_count            BIGINT      NOT NULL DEFAULT 0,
    input_tokens_sum                BIGINT      NOT NULL DEFAULT 0,
    input_tokens_known              BIGINT      NOT NULL DEFAULT 0,
    output_tokens_sum               BIGINT      NOT NULL DEFAULT 0,
    output_tokens_known             BIGINT      NOT NULL DEFAULT 0,
    -- [PG 18] Virtual generated column (zero storage/WAL overhead; not indexed).
    total_tokens                    BIGINT      GENERATED ALWAYS AS (input_tokens_sum + output_tokens_sum) VIRTUAL,
    cache_read_tokens_sum           BIGINT      NOT NULL DEFAULT 0,
    cache_read_tokens_known         BIGINT      NOT NULL DEFAULT 0,
    cache_write_tokens_sum          BIGINT      NOT NULL DEFAULT 0,
    cache_write_tokens_known        BIGINT      NOT NULL DEFAULT 0,
    reasoning_tokens_sum            BIGINT      NOT NULL DEFAULT 0,
    reasoning_tokens_known          BIGINT      NOT NULL DEFAULT 0,
    duration_ms_sum                 BIGINT      NOT NULL DEFAULT 0,
    duration_ms_count               BIGINT      NOT NULL DEFAULT 0,
    first_token_ms_sum              BIGINT      NOT NULL DEFAULT 0,
    first_token_ms_count            BIGINT      NOT NULL DEFAULT 0,
    successful_attempt_count        BIGINT      NOT NULL DEFAULT 0,
    successful_output_known_count   BIGINT      NOT NULL DEFAULT 0,
    successful_duration_known_count BIGINT      NOT NULL DEFAULT 0,
    successful_output_sum           BIGINT      NOT NULL DEFAULT 0,
    successful_duration_sum         BIGINT      NOT NULL DEFAULT 0,
    last_used_at                    TIMESTAMPTZ NOT NULL,
    cost_custom_nanos               BIGINT      NOT NULL DEFAULT 0,
    cost_usd_unconverted_nanos      BIGINT      NOT NULL DEFAULT 0,
    cost_known_count                BIGINT      NOT NULL DEFAULT 0,
    cost_unknown_count              BIGINT      NOT NULL DEFAULT 0,
    payg_cost_custom_nanos          BIGINT      NOT NULL DEFAULT 0,
    payg_cost_usd_unconverted_nanos BIGINT      NOT NULL DEFAULT 0,
    payg_cost_known_count           BIGINT      NOT NULL DEFAULT 0,
    payg_cost_unknown_count         BIGINT      NOT NULL DEFAULT 0,
    billing_custom_nanos            BIGINT      NOT NULL DEFAULT 0,
    billing_usd_unconverted_nanos   BIGINT      NOT NULL DEFAULT 0,
    billing_charged_count           BIGINT      NOT NULL DEFAULT 0,
    billing_unknown_count           BIGINT      NOT NULL DEFAULT 0,
    image_count_sum                 BIGINT      NOT NULL DEFAULT 0,
    input_characters_sum            BIGINT      NOT NULL DEFAULT 0,
    audio_duration_ms_sum           BIGINT      NOT NULL DEFAULT 0,
    audio_duration_known_count      BIGINT      NOT NULL DEFAULT 0,
    tps_excluded_attempt_count      BIGINT      NOT NULL DEFAULT 0
                                                CHECK (tps_excluded_attempt_count >= 0),
    PRIMARY KEY (scope, identity, bucket_start),
    CHECK ((billing_scope_kind IS NULL) = (billing_scope_id IS NULL))
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

CREATE INDEX idx_usage_rollups_15m_window
    ON usage_rollups_15m (scope, bucket_start);

CREATE INDEX idx_usage_rollups_15m_owner_user
    ON usage_rollups_15m (owner_user_id, bucket_start)
    WHERE owner_user_id IS NOT NULL;

-- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调] Zero write/disk overhead while end_user_id IS NULL.
CREATE INDEX idx_usage_rollups_15m_end_user
    ON usage_rollups_15m (tenant_id, end_user_id, bucket_start)
    WHERE end_user_id IS NOT NULL;

-- Protected non-recomputable historical 15-minute model breakdown rollups
-- (migrated losslessly from legacy `stats_model_breakdown_archive` + live fold
-- of any un-folded `stats_model_facts` at cutover). Replaces `stats_model_live`
-- and `stats_model_breakdown_buckets` views.
CREATE TABLE model_rollups_15m (
    filter_scope            TEXT        NOT NULL,
    filter_id               TEXT        NOT NULL,
    model_kind              TEXT        NOT NULL,
    bucket_start            TIMESTAMPTZ NOT NULL,
    provider_id             TEXT        NOT NULL,
    model_key               TEXT        NOT NULL,
    label                   TEXT        NOT NULL,
    request_count           BIGINT      NOT NULL DEFAULT 0,
    input_tokens_sum        BIGINT      NOT NULL DEFAULT 0,
    input_tokens_known      BIGINT      NOT NULL DEFAULT 0,
    output_tokens_sum       BIGINT      NOT NULL DEFAULT 0,
    output_tokens_known     BIGINT      NOT NULL DEFAULT 0,
    cache_read_tokens_sum   BIGINT      NOT NULL DEFAULT 0,
    cache_read_tokens_known BIGINT      NOT NULL DEFAULT 0,
    cache_write_tokens_sum  BIGINT      NOT NULL DEFAULT 0,
    cache_write_tokens_known BIGINT     NOT NULL DEFAULT 0,
    PRIMARY KEY (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key)
) WITH (
    fillfactor = 75,
    autovacuum_vacuum_scale_factor = 0.02,
    autovacuum_vacuum_threshold = 50
);

CREATE INDEX idx_model_rollups_15m_window
    ON model_rollups_15m (filter_scope, model_kind, bucket_start);


-- ============================================================================
-- SECTION 7: UNIFIED OPERATION AUDIT LOG (1 monthly partitioned table)
-- [RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]
-- ============================================================================
-- Unified append-only audit sink for CE and EE (replaces legacy EE
-- `ee_membership_audit` with zero dual-write: `domain = 'membership'`,
-- `action = 'membership.' || kind`).
-- Operational Discipline (enforced by application & DB privileges, 0 triggers):
--   1. Succeeded mutations write `audit_events` inside the SAME DB transaction.
--   2. Denied / failed attempts write via an independent short transaction so
--      caller rollback never swallows security / abuse logs.
--   3. `changes_json` uses allowlist-only redaction (sensitive fields fixed to
--      `"[REDACTED]"`).
--   4. Runtime DB role has NO `UPDATE`/`DELETE` privileges; expired months are
--      archived and unloaded via `ALTER TABLE audit_events DETACH PARTITION ...
--      CONCURRENTLY` + `DROP TABLE` (0 DEFAULT partitions).

CREATE TABLE audit_events (
    occurred_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- [PG 18] Native RFC 9562 time-ordered UUIDv7 default.
    event_id        UUID        NOT NULL DEFAULT uuidv7(),
    tenant_id       TEXT        NOT NULL DEFAULT 'default'
                                CHECK (length(btrim(tenant_id)) > 0),
    -- NULL for platform-level / cross-project operations.
    project_id      TEXT        CHECK (project_id IS NULL OR length(btrim(project_id)) > 0),
    actor_kind      TEXT        NOT NULL
                                CHECK (actor_kind IN ('admin', 'member', 'end_user', 'api_key', 'cli', 'system')),
    actor_id        TEXT        CHECK (actor_id IS NULL OR length(btrim(actor_id)) > 0),
    actor_label     TEXT,
    session_id      TEXT,
    client_ip       INET,
    user_agent      TEXT,
    domain          TEXT        NOT NULL CHECK (length(btrim(domain)) > 0),
    -- Canonical `resource.verb` identifier (e.g. `api_key.create`, `membership.revoke`).
    action          TEXT        NOT NULL CHECK (length(btrim(action)) > 0),
    outcome         TEXT        NOT NULL CHECK (outcome IN ('succeeded', 'denied', 'failed')),
    error_code      TEXT,
    reason          TEXT,
    target_kind     TEXT        CHECK (target_kind IS NULL OR length(btrim(target_kind)) > 0),
    target_id       TEXT        CHECK (target_id IS NULL OR length(btrim(target_id)) > 0),
    target_label    TEXT,
    changes_json    JSONB       NOT NULL DEFAULT '{}'::jsonb
                                CHECK (jsonb_typeof(changes_json) = 'object'),
    request_id      TEXT,
    PRIMARY KEY (occurred_at, event_id)
) PARTITION BY RANGE (occurred_at);

CREATE INDEX idx_audit_events_tenant_project_time
    ON audit_events (tenant_id, project_id, occurred_at DESC);

CREATE INDEX idx_audit_events_tenant_actor_time
    ON audit_events (tenant_id, actor_kind, actor_id, occurred_at DESC);

CREATE INDEX idx_audit_events_tenant_target_time
    ON audit_events (tenant_id, target_kind, target_id, occurred_at DESC);

CREATE INDEX idx_audit_events_tenant_action_time
    ON audit_events (tenant_id, action, occurred_at DESC);

CREATE INDEX idx_audit_events_occurred_at_brin
    ON audit_events USING BRIN (occurred_at)
    WITH (pages_per_range = 32, autosummarize = on);


-- ============================================================================
-- SECTION 8: MANDATORY FRESH-DATABASE SEED ROWS
-- ============================================================================

INSERT INTO projects (
    id,
    tenant_id,
    name,
    description,
    is_default,
    is_enabled,
    allow_all_models,
    feature_overrides_json
) VALUES (
    'default',
    'default',
    'Default',
    '',
    TRUE,
    TRUE,
    TRUE,
    '{}'::jsonb
) ON CONFLICT (id) DO NOTHING;

INSERT INTO settings (name, value)
VALUES
    ('web_access_search_provider_ids', '[]'),
    ('web_access_fetch_provider_ids',  '[]'),
    ('outbound_proxy',                 '{"url":"","bypass":"","force_http1":false}'),
    ('update_use_proxy',               'false')
ON CONFLICT (name) DO NOTHING;

INSERT INTO prompt_admission_epoch (id, epoch)
VALUES (1, 0)
ON CONFLICT (id) DO NOTHING;


-- ============================================================================
-- SECTION 9: INITIAL ROLLING PARTITION BOOTSTRAP (NO DEFAULT PARTITIONS)
-- ============================================================================
-- D3 Hard Rule: Declarative partitioned tables MUST NOT define `DEFAULT`
-- partitions because PostgreSQL blocks `ALTER TABLE ... DETACH PARTITION ...
-- CONCURRENTLY` whenever a DEFAULT partition exists on the parent table.
-- Instead, this idempotent bootstrap block pre-creates rolling initial child
-- partitions (`[CURRENT_DATE - 1, CURRENT_DATE + 7]` daily = 9 × 12 = 108;
-- `[this_month, +2 months]` monthly = 3 × 5 = 15; total = 123 child partitions)
-- so writes succeed immediately on a fresh database, and
-- `stravia-db::PartitionMaintainer` continuously extends & detaches them.

DO $$
DECLARE
    d               DATE;
    d_next          DATE;
    d_suffix        TEXT;
    m_start         TIMESTAMPTZ;
    m_end           TIMESTAMPTZ;
    m_suffix        TEXT;
    m_offset        INTEGER;
    daily_tbl       TEXT;
    daily_tables    TEXT[] := ARRAY[
        'interaction_observations',
        'inference_run_observations',
        'model_turn_observations',
        'target_attempt_observations',
        'rejected_request_observations',
        'observation_events',
        'observation_event_contents',
        'observation_ephemeral_refs',
        'observation_tail_sources',
        'credential_mapping_reuses',
        'history_search_interactions',
        'history_search_segments'
    ];
    monthly_tbl     TEXT;
    monthly_tables  TEXT[] := ARRAY[
        'billing_entries',
        'provider_allowance_samples',
        'worker_telemetry_buckets',
        'worker_telemetry_gpu_buckets',
        'audit_events'
    ];
BEGIN
    -- Pre-create 9 daily partitions: yesterday .. today + 7 days (UTC).
    FOR i IN -1..7 LOOP
        d        := (CURRENT_TIMESTAMP AT TIME ZONE 'UTC')::date + i;
        d_next   := d + 1;
        d_suffix := to_char(d, 'YYYYMMDD');
        FOREACH daily_tbl IN ARRAY daily_tables LOOP
            EXECUTE format(
                'CREATE TABLE IF NOT EXISTS %I PARTITION OF %I FOR VALUES FROM (%L) TO (%L)',
                daily_tbl || '_p' || d_suffix,
                daily_tbl,
                d,
                d_next
            );
        END LOOP;
    END LOOP;

    -- Pre-create 3 monthly partitions: current month .. current month + 2 (UTC).
    FOR m_offset IN 0..2 LOOP
        m_start  := (date_trunc('month', CURRENT_TIMESTAMP AT TIME ZONE 'UTC') + make_interval(months => m_offset)) AT TIME ZONE 'UTC';
        m_end    := (date_trunc('month', CURRENT_TIMESTAMP AT TIME ZONE 'UTC') + make_interval(months => m_offset + 1)) AT TIME ZONE 'UTC';
        m_suffix := to_char(m_start AT TIME ZONE 'UTC', 'YYYYMM');
        FOREACH monthly_tbl IN ARRAY monthly_tables LOOP
            IF monthly_tbl = 'audit_events' THEN
                EXECUTE format(
                    'CREATE TABLE IF NOT EXISTS %I PARTITION OF %I FOR VALUES FROM (%L) TO (%L) '
                    || 'WITH (fillfactor = 100, autovacuum_vacuum_insert_scale_factor = 0.05)',
                    monthly_tbl || '_p' || m_suffix,
                    monthly_tbl,
                    m_start,
                    m_end
                );
            ELSE
                EXECUTE format(
                    'CREATE TABLE IF NOT EXISTS %I PARTITION OF %I FOR VALUES FROM (%L) TO (%L)',
                    monthly_tbl || '_p' || m_suffix,
                    monthly_tbl,
                    m_start,
                    m_end
                );
            END IF;
        END LOOP;
    END LOOP;
END $$;


-- ============================================================================
-- SECTION 10: EXTENDED PLANNER STATISTICS & SKEWED COLUMN SAMPLING (P1)
-- ============================================================================
-- Placed AFTER Section 9 partition bootstrap so `ALTER TABLE <parent> ALTER
-- COLUMN ... SET STATISTICS 1000` propagates `attstattarget = 1000` to both
-- the partitioned parent and all 123 pre-created leaf partitions.
-- Note for `stravia-db::PartitionMaintainer`: because `CREATE TABLE child
-- PARTITION OF parent` does NOT copy `attstattarget` in PG 18 (empirically
-- verified on PG 18.7), `PartitionMaintainer` should mirror `SET STATISTICS 1000`
-- onto newly pre-created partitions for these skewed columns.

-- Multi-column extended statistics (`dependencies, ndistinct`) on correlated columns:
CREATE STATISTICS IF NOT EXISTS stats_api_keys_project_enabled (dependencies, ndistinct)
    ON project_id, is_enabled FROM api_keys;

CREATE STATISTICS IF NOT EXISTS stats_provider_models_provider_presence (dependencies, ndistinct)
    ON provider_id, presence, selection_policy FROM provider_models;

CREATE STATISTICS IF NOT EXISTS stats_model_backends_model_provider (dependencies, ndistinct)
    ON model_id, backend_kind, provider_id, enabled FROM model_backends;

CREATE STATISTICS IF NOT EXISTS stats_turn_nodes_scope_kind (dependencies, ndistinct)
    ON scope_id, kind, deleting FROM turn_nodes;

-- Partitioned-parent extended statistics (supported natively on PG 18.7):
CREATE STATISTICS IF NOT EXISTS stats_interaction_obs_project_status (dependencies, ndistinct)
    ON project_id, status FROM interaction_observations;

CREATE STATISTICS IF NOT EXISTS stats_target_attempts_provider_model (dependencies, ndistinct)
    ON provider_id, upstream_model, status FROM target_attempt_observations;

CREATE STATISTICS IF NOT EXISTS stats_billing_entries_tenant_project_key (dependencies, ndistinct)
    ON tenant_id, project_id, api_key_id FROM billing_entries;

CREATE STATISTICS IF NOT EXISTS stats_audit_events_tenant_project_action (dependencies, ndistinct)
    ON tenant_id, project_id, domain, action FROM audit_events;

-- Higher MCV / histogram resolution (`STATISTICS 1000`) on skewed tenant/key/provider columns:
ALTER TABLE projects                    ALTER COLUMN tenant_id      SET STATISTICS 1000;
ALTER TABLE api_keys                    ALTER COLUMN project_id     SET STATISTICS 1000;
ALTER TABLE api_keys                    ALTER COLUMN owner_user_id  SET STATISTICS 1000;
ALTER TABLE provider_models             ALTER COLUMN provider_id    SET STATISTICS 1000;
ALTER TABLE provider_models             ALTER COLUMN model_id       SET STATISTICS 1000;
ALTER TABLE model_backends              ALTER COLUMN model_id       SET STATISTICS 1000;
ALTER TABLE model_backends              ALTER COLUMN provider_id    SET STATISTICS 1000;
ALTER TABLE interaction_observations    ALTER COLUMN project_id     SET STATISTICS 1000;
ALTER TABLE interaction_observations    ALTER COLUMN principal      SET STATISTICS 1000;
ALTER TABLE target_attempt_observations ALTER COLUMN provider_id    SET STATISTICS 1000;
ALTER TABLE target_attempt_observations ALTER COLUMN upstream_model SET STATISTICS 1000;
ALTER TABLE billing_entries             ALTER COLUMN tenant_id      SET STATISTICS 1000;
ALTER TABLE billing_entries             ALTER COLUMN project_id     SET STATISTICS 1000;
ALTER TABLE billing_entries             ALTER COLUMN api_key_id     SET STATISTICS 1000;
ALTER TABLE usage_rollups_15m           ALTER COLUMN tenant_id      SET STATISTICS 1000;
ALTER TABLE usage_rollups_15m           ALTER COLUMN owner_user_id  SET STATISTICS 1000;
ALTER TABLE audit_events                ALTER COLUMN tenant_id      SET STATISTICS 1000;
ALTER TABLE audit_events                ALTER COLUMN project_id     SET STATISTICS 1000;
ALTER TABLE audit_events                ALTER COLUMN action         SET STATISTICS 1000;
