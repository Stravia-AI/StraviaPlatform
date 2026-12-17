ALTER TABLE api_keys ADD COLUMN history_recall_enabled INTEGER NOT NULL DEFAULT 0;

DROP TRIGGER api_keys_boolean_insert;
DROP TRIGGER api_keys_boolean_update;

CREATE TRIGGER api_keys_boolean_insert BEFORE INSERT ON api_keys
WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))
  OR (typeof(NEW.history_recall_enabled) <> 'integer' OR NEW.history_recall_enabled NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;

CREATE TRIGGER api_keys_boolean_update BEFORE UPDATE ON api_keys
WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))
  OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))
  OR (typeof(NEW.history_recall_enabled) <> 'integer' OR NEW.history_recall_enabled NOT IN (0, 1))
BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;
