-- 与 CLI 身份分开，避免在途删除 Key 后丢失个人消费归属。历史记录不按当前归属回填。
ALTER TABLE interaction_observations ADD COLUMN api_key_owner_user_id TEXT;
