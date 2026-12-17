-- Expand-phase migration introducing Projects as the configuration, route,
-- and aggregate quota container for API keys, with a built-in protected
-- Default Project. Legacy API key policy columns and `api_key_models` are
-- intentionally retained during the Expand phase.

CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    is_default BOOLEAN NOT NULL DEFAULT FALSE,
    is_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    expires_at TIMESTAMPTZ,
    rpm_limit INTEGER CHECK (rpm_limit IS NULL OR rpm_limit > 0),
    spend_limit_nanos BIGINT CHECK (spend_limit_nanos IS NULL OR spend_limit_nanos > 0),
    allow_all_models BOOLEAN NOT NULL DEFAULT TRUE,
    feature_overrides_json JSONB NOT NULL DEFAULT '{}'::jsonb
        CHECK (jsonb_typeof(feature_overrides_json) = 'object'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE UNIQUE INDEX idx_projects_single_default
    ON projects (is_default)
    WHERE is_default = TRUE;

CREATE TABLE project_models (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    model_id   TEXT NOT NULL REFERENCES models(id) ON DELETE CASCADE,
    PRIMARY KEY (project_id, model_id)
);

CREATE TABLE project_spend (
    project_id                  TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    spent_custom_nanos          BIGINT NOT NULL DEFAULT 0,
    spent_usd_unconverted_nanos BIGINT NOT NULL DEFAULT 0,
    reset_at                    TEXT,
    updated_at                  TEXT NOT NULL
);

INSERT INTO projects (
    id,
    name,
    description,
    is_default,
    is_enabled,
    allow_all_models,
    feature_overrides_json
) VALUES (
    'default',
    'Default',
    '',
    TRUE,
    TRUE,
    TRUE,
    '{}'::jsonb
)
ON CONFLICT (id) DO NOTHING;

ALTER TABLE api_keys
    ADD COLUMN project_id TEXT NOT NULL DEFAULT 'default' REFERENCES projects(id) ON DELETE RESTRICT;

CREATE INDEX idx_api_keys_project_id ON api_keys (project_id);
