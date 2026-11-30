-- Explicitly track unrestricted model access on API keys so an empty
-- `api_key_models` set can represent zero allowed models when restricted.
DROP TRIGGER api_keys_boolean_insert;
DROP TRIGGER api_keys_boolean_update;

ALTER TABLE api_keys ADD COLUMN allow_all_models INTEGER NOT NULL DEFAULT 1;

UPDATE api_keys
SET allow_all_models = CASE
    WHEN EXISTS (
        SELECT 1 FROM api_key_models WHERE api_key_models.api_key_id = api_keys.id
    ) THEN 0
    ELSE 1
END;

CREATE TRIGGER api_keys_boolean_insert BEFORE INSERT ON api_keys
WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.mcp_access_enabled) <> 'integer' OR NEW.mcp_access_enabled NOT IN (0, 1))
  OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))
  OR (typeof(NEW.allow_all_models) <> 'integer' OR NEW.allow_all_models NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TRIGGER api_keys_boolean_update BEFORE UPDATE ON api_keys
WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.mcp_access_enabled) <> 'integer' OR NEW.mcp_access_enabled NOT IN (0, 1))
  OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))
  OR (typeof(NEW.allow_all_models) <> 'integer' OR NEW.allow_all_models NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;
