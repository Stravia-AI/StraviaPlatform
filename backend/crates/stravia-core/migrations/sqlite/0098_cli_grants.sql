-- 默认项目是设备偏好，不是授权范围。项目被删除后保留 ID，不能回退至实例默认项目。
CREATE TABLE cli_grants (
    id TEXT PRIMARY KEY NOT NULL,
    auth_mode TEXT NOT NULL,
    user_id TEXT NOT NULL,
    credential_revision INTEGER NOT NULL,
    default_project_id TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    code_challenge TEXT,
    redirect_uri TEXT,
    expires_at INTEGER NOT NULL,
    revoked_at INTEGER,
    CHECK ((code_challenge IS NULL) = (redirect_uri IS NULL))
);
CREATE INDEX cli_grants_expiry ON cli_grants (expires_at);
