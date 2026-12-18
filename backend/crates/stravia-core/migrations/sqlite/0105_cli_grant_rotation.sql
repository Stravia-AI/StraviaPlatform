-- 保留 0098 已签发令牌的原到期时间，不替旧登录生成续期凭据。
ALTER TABLE cli_grants ADD COLUMN refresh_hash TEXT;
ALTER TABLE cli_grants ADD COLUMN issued_at INTEGER;
ALTER TABLE cli_grants ADD COLUMN access_expires_at INTEGER;
CREATE UNIQUE INDEX cli_grants_refresh ON cli_grants (refresh_hash) WHERE refresh_hash IS NOT NULL;
