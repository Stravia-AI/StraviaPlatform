CREATE TABLE user_rpm_limits (
    user_id TEXT PRIMARY KEY,
    rpm_limit INTEGER CHECK (rpm_limit > 0)
);
