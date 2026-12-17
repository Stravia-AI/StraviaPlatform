-- Expand-phase migration introducing Projects as the configuration, route,
-- and aggregate quota container for API keys, with a built-in protected
-- Default Project. Legacy API key policy columns and `api_key_models` are
-- intentionally retained during the Expand phase.

CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    is_default INTEGER NOT NULL DEFAULT 0,
    is_enabled INTEGER NOT NULL DEFAULT 1,
    expires_at TEXT,
    rpm_limit INTEGER CHECK (rpm_limit IS NULL OR rpm_limit > 0),
    spend_limit_nanos INTEGER CHECK (spend_limit_nanos IS NULL OR spend_limit_nanos > 0),
    allow_all_models INTEGER NOT NULL DEFAULT 1,
    feature_overrides_json TEXT NOT NULL DEFAULT '{}'
        CHECK (json_valid(feature_overrides_json) AND json_type(feature_overrides_json) = 'object'),
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE UNIQUE INDEX idx_projects_single_default
    ON projects (is_default)
    WHERE is_default = 1;

CREATE TRIGGER projects_boolean_insert BEFORE INSERT ON projects
WHEN (typeof(NEW.is_default) <> 'integer' OR NEW.is_default NOT IN (0, 1))
  OR (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.allow_all_models) <> 'integer' OR NEW.allow_all_models NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TRIGGER projects_boolean_update BEFORE UPDATE ON projects
WHEN (typeof(NEW.is_default) <> 'integer' OR NEW.is_default NOT IN (0, 1))
  OR (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.allow_all_models) <> 'integer' OR NEW.allow_all_models NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TABLE project_models (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    model_id   TEXT NOT NULL REFERENCES models(id) ON DELETE CASCADE,
    PRIMARY KEY (project_id, model_id)
);

CREATE TABLE project_spend (
    project_id                  TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    spent_custom_nanos          INTEGER NOT NULL DEFAULT 0,
    spent_usd_unconverted_nanos INTEGER NOT NULL DEFAULT 0,
    reset_at                    TEXT,
    updated_at                  TEXT NOT NULL
);

INSERT OR IGNORE INTO projects (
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
    1,
    1,
    1,
    '{}'
);

ALTER TABLE api_keys
    ADD COLUMN project_id TEXT REFERENCES projects(id) ON DELETE RESTRICT;

UPDATE api_keys SET project_id = 'default' WHERE project_id IS NULL;

CREATE TRIGGER api_keys_project_id_default_insert
AFTER INSERT ON api_keys
WHEN NEW.project_id IS NULL
BEGIN
    UPDATE api_keys SET project_id = 'default' WHERE id = NEW.id;
END;

CREATE TRIGGER api_keys_project_id_not_null_update
BEFORE UPDATE OF project_id ON api_keys
WHEN NEW.project_id IS NULL OR trim(NEW.project_id) = ''
BEGIN
    SELECT RAISE(ABORT, 'api_keys.project_id must not be null or empty');
END;

CREATE INDEX idx_api_keys_project_id ON api_keys (project_id);
