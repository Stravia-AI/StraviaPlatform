-- Explicitly track unrestricted model access on API keys so an empty
-- `api_key_models` set can represent zero allowed models when restricted.
ALTER TABLE api_keys ADD COLUMN allow_all_models BOOLEAN NOT NULL DEFAULT TRUE;

UPDATE api_keys
SET allow_all_models = NOT EXISTS (
    SELECT 1 FROM api_key_models WHERE api_key_models.api_key_id = api_keys.id
);
