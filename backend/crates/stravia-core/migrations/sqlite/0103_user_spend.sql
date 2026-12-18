-- 用户标识来自管理身份，不依赖项目、密钥或会话的生命周期。旧账不重算。
CREATE TABLE user_spend (
    user_id TEXT PRIMARY KEY NOT NULL,
    spend_limit_nanos BIGINT CHECK (spend_limit_nanos IS NULL OR spend_limit_nanos > 0),
    spent_custom_nanos BIGINT NOT NULL DEFAULT 0,
    spent_usd_unconverted_nanos BIGINT NOT NULL DEFAULT 0,
    reset_at TEXT,
    reset_policy TEXT,
    next_reset_at BIGINT
);

-- 个人所有者不可变；删除时仅保留计量身份，供在途结算与长期统计使用，不保留凭据。
CREATE TABLE deleted_personal_key_owners (
    api_key_id TEXT PRIMARY KEY NOT NULL,
    owner_user_id TEXT NOT NULL
);

CREATE VIEW personal_key_owners AS
SELECT id AS api_key_id, owner_user_id FROM api_keys WHERE owner_user_id IS NOT NULL
UNION ALL
SELECT api_key_id, owner_user_id FROM deleted_personal_key_owners;

CREATE TRIGGER retain_personal_key_owner AFTER DELETE ON api_keys
WHEN OLD.owner_user_id IS NOT NULL
BEGIN
    INSERT INTO deleted_personal_key_owners VALUES (OLD.id, OLD.owner_user_id);
END;

CREATE TRIGGER user_spend_credit_insert AFTER INSERT ON target_attempt_observations
WHEN NEW.billing_state = 'charged'
BEGIN
    INSERT INTO user_spend(user_id, spent_custom_nanos, spent_usd_unconverted_nanos)
    SELECT o.owner_user_id, COALESCE(NEW.billing_custom_nanos, 0),
        CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END
    FROM model_turn_observations t
    JOIN personal_key_owners o ON o.api_key_id = t.api_key_id
    WHERE t.id = NEW.model_turn_id
    ON CONFLICT(user_id) DO UPDATE SET
        spent_custom_nanos = user_spend.spent_custom_nanos + excluded.spent_custom_nanos,
        spent_usd_unconverted_nanos = user_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos;
END;

CREATE TRIGGER user_spend_credit_update AFTER UPDATE OF billing_state ON target_attempt_observations
WHEN NEW.billing_state = 'charged' AND OLD.billing_state IS NOT 'charged'
BEGIN
    INSERT INTO user_spend(user_id, spent_custom_nanos, spent_usd_unconverted_nanos)
    SELECT o.owner_user_id, COALESCE(NEW.billing_custom_nanos, 0),
        CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END
    FROM model_turn_observations t
    JOIN personal_key_owners o ON o.api_key_id = t.api_key_id
    WHERE t.id = NEW.model_turn_id
    ON CONFLICT(user_id) DO UPDATE SET
        spent_custom_nanos = user_spend.spent_custom_nanos + excluded.spent_custom_nanos,
        spent_usd_unconverted_nanos = user_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos;
END;
