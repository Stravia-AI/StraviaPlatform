CREATE TABLE user_rpm_limits (
    user_id TEXT PRIMARY KEY NOT NULL,
    rpm_limit INTEGER CHECK (rpm_limit > 0 AND rpm_limit <= 2147483647)
);
